// SPDX-License-Identifier: MPL-2.0
//! Engine request R42 (KI-NT-031..035): on loopback with no loss, a
//! 4 to 7 ms round trip and a few milliseconds of read jitter on a loaded host, a server peer's
//! send-rate target fell from 63 to 5 kB/s in 40 s while a strategy match needed 40 to 200 kB/s,
//! and the client then failed the link on a reassembly stall.
//!
//! Everything runs in virtual time on two real `Connection`s; no sockets, no sleeps, no
//! wall-clock asserts. The "host" is modelled as two endpoints that read and write their sockets
//! once per frame: a frame lasts a few milliseconds plus a seeded jitter, and now and then a
//! loaded host stalls a frame for tens of milliseconds. Nothing is ever lost and nothing limits
//! the rate: any cut is the controller reading the endpoints' own read phase as a queue.

use regia_net::connection::{Channel, Connection, LinkConfig, LinkStats, StreamId};

/// A small seeded generator (xorshift64*), so a run replays exactly.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    fn chance(&mut self, p: f64) -> bool {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64 <= p
    }
}

/// One loopback host shape.
#[derive(Debug, Clone, Copy)]
struct Host {
    /// One-way delay of the loopback path, milliseconds.
    one_way_ms: u64,
    /// Each endpoint's frame: this long plus up to `frame_jitter_ms` more.
    frame_ms: u64,
    frame_jitter_ms: u64,
    /// The chance that a frame is a loaded host's stall, and how long a stall lasts at most.
    stall_chance: f64,
    stall_ms: u64,
    /// Which side stalls: 0 both, 1 the server only, 2 the client only.
    stall_side: u8,
    /// The server's deltas: one every `delta_every_ms`, `delta_min..=delta_max` bytes, reliable.
    delta_every_ms: u64,
    delta_min: usize,
    delta_max: usize,
    /// A large snapshot chunk every `chunk_every_ms` (0: none), `chunk_bytes` long.
    chunk_every_ms: u64,
    chunk_bytes: usize,
}

/// What a run saw, per second and in total.
#[derive(Debug, Default)]
struct Outcome {
    /// One line per second: the server's target to the client and what its controller read.
    seconds: Vec<String>,
    /// The lowest target after the first five seconds, bytes per second.
    lowest_target: u32,
    cuts: u64,
    failure: Option<String>,
    /// Bytes the game handed the server's link, and bytes the client received.
    offered: u64,
    delivered: u64,
    /// The longest a delta waited between `send` and its arrival at the client, milliseconds.
    worst_delta_wait_ms: u64,
    worst_stall_ms: u64,
    final_stats: Option<LinkStats>,
}

/// Runs `seconds` of the match on `host` with `seed`, the server's link on the defaults.
fn run(host: Host, seed: u64, seconds: u64) -> Outcome {
    run_with(host, seed, seconds, LinkConfig::default())
}

/// [`run`] with the server's link configured.
fn run_with(host: Host, seed: u64, seconds: u64, server_link: LinkConfig) -> Outcome {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut server = Connection::new(server_link);
    let mut client = Connection::new(LinkConfig::default());
    // Datagrams on the wire: (arrival time, body). Loopback keeps order.
    let mut to_client: std::collections::VecDeque<(u64, Vec<u8>)> = Default::default();
    let mut to_server: std::collections::VecDeque<(u64, Vec<u8>)> = Default::default();
    let mut next_server_frame = 0u64;
    let mut next_client_frame = 0u64;
    let mut next_delta = 1_000u64;
    let mut next_chunk = if host.chunk_every_ms > 0 { 3_000 } else { u64::MAX };
    let mut sent_at: std::collections::VecDeque<(u32, u64)> = Default::default();
    let mut seq = 0u32;
    let mut out = Outcome {
        lowest_target: u32::MAX,
        ..Outcome::default()
    };
    let frame = |rng: &mut Rng, server_side: bool| {
        let mut f = host.frame_ms + rng.below(host.frame_jitter_ms + 1);
        let stalls = match host.stall_side {
            1 => server_side,
            2 => !server_side,
            _ => true,
        };
        if rng.chance(host.stall_chance) && stalls {
            f += rng.below(host.stall_ms + 1);
        }
        f.max(1)
    };
    let end = seconds * 1_000;
    for now in 0..end {
        if now == next_server_frame {
            next_server_frame = now + frame(&mut rng, true);
            // Read what arrived, then run the game and send.
            while to_server.front().is_some_and(|(at, _)| *at <= now) {
                let (_, p) = to_server.pop_front().expect("front");
                if let Err(e) = server.receive(&p, now) {
                    out.failure = Some(format!("server at {now} ms: {e}"));
                }
            }
            while server.next_message().is_some() {}
            while now >= next_delta {
                let len = host.delta_min + rng.below((host.delta_max - host.delta_min + 1) as u64) as usize;
                let mut m = vec![0u8; len.max(8)];
                m[..4].copy_from_slice(&seq.to_le_bytes());
                if server.send(Channel::GAME_RPC, m, 0).is_ok() {
                    sent_at.push_back((seq, next_delta));
                    out.offered += len as u64;
                    seq += 1;
                }
                next_delta += host.delta_every_ms;
            }
            if now >= next_chunk {
                let mut m = vec![0u8; host.chunk_bytes];
                m[..4].copy_from_slice(&u32::MAX.to_le_bytes());
                if server.send(Channel::Stream(StreamId::REPLICATION), m, 0).is_ok() {
                    out.offered += host.chunk_bytes as u64;
                }
                next_chunk += host.chunk_every_ms;
            }
            for p in server.poll(now, &[]) {
                to_client.push_back((now + host.one_way_ms, p));
            }
        }
        if now == next_client_frame {
            next_client_frame = now + frame(&mut rng, false);
            while to_client.front().is_some_and(|(at, _)| *at <= now) {
                let (_, p) = to_client.pop_front().expect("front");
                if let Err(e) = client.receive(&p, now) {
                    out.failure = Some(format!("client at {now} ms: {e}"));
                }
            }
            while let Some((channel, m)) = client.next_message() {
                out.delivered += m.len() as u64;
                if channel == Channel::GAME_RPC {
                    let n = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
                    while let Some(&(s, at)) = sent_at.front() {
                        if s > n {
                            break;
                        }
                        sent_at.pop_front();
                        out.worst_delta_wait_ms = out.worst_delta_wait_ms.max(now - at);
                    }
                }
            }
            // The client sends an input every frame (small, reliable inputs lane).
            let _ = client.send(Channel::Unreliable, vec![7u8; 24], 0);
            for p in client.poll(now, &[]) {
                to_server.push_back((now + host.one_way_ms, p));
            }
        }
        out.worst_stall_ms = out.worst_stall_ms.max(client.stats().reassembly_stall_ms);
        if let Some(f) = client.failure().or(server.failure()) {
            out.failure.get_or_insert(format!("{f:?} at {now} ms"));
            break;
        }
        if (now + 1).is_multiple_of(1_000) {
            let s = server.stats();
            let rc = server.rate_controller();
            out.seconds.push(format!(
                "{:>3} s target {:>7} delivery {:>9.0} cuts {:>2} queue {:>6.1} {:?} drains {} unconfirmed {} lost {} spurious {} loss {:.3} rtt {:.1} min {:.1} resends {}",
                (now + 1) / 1_000,
                s.rate_target_bps,
                rc.delivery_bytes_per_second(),
                s.rate_cuts,
                rc.queue_delay_ms(),
                rc.state(),
                rc.drains(),
                rc.unconfirmed_overuse(),
                s.packets_lost,
                s.spurious_losses,
                rc.loss_fraction(),
                s.rtt_ms,
                s.min_rtt_ms,
                s.reliable_resends,
            ));
            if now >= 5_000 {
                out.lowest_target = out.lowest_target.min(s.rate_target_bps);
            }
        }
    }
    out.cuts = server.stats().rate_cuts;
    out.final_stats = Some(server.stats());
    out
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The loaded-host shape R42 names: 2 ms each way (4 to 7 ms round trips with the read phase), a
/// 1 to 4 ms frame, a stall of up to 30 ms on one frame in fifty, deltas of 2 to 10 kB twenty
/// times a second (40 to 200 kB/s) and a 48 kB snapshot chunk every 5 s.
fn r42_host() -> Host {
    Host {
        one_way_ms: env_u64("R42_ONE_WAY", 2),
        frame_ms: env_u64("R42_FRAME", 1),
        frame_jitter_ms: env_u64("R42_FRAME_JITTER", 3),
        stall_chance: env_u64("R42_STALL_PERMILLE", 20) as f64 / 1_000.0,
        stall_ms: env_u64("R42_STALL_MS", 30),
        stall_side: env_u64("R42_STALL_SIDE", 0) as u8,
        delta_every_ms: env_u64("R42_DELTA_EVERY", 50),
        delta_min: env_u64("R42_DELTA_MIN", 2_000) as usize,
        delta_max: env_u64("R42_DELTA_MAX", 10_000) as usize,
        chunk_every_ms: env_u64("R42_CHUNK_EVERY", 5_000),
        chunk_bytes: env_u64("R42_CHUNK", 48 * 1024) as usize,
    }
}

/// Exploration aid: `R42_SEEDS=1..N` and the `R42_*` shape variables, `--nocapture`.
#[test]
fn r42_explore() {
    let Some(seeds) = std::env::var("R42_SEEDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    if std::env::var("R42_TRACE").is_ok() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("regia_net::cc=trace")
            .with_test_writer()
            .try_init();
    }
    let host = r42_host();
    let secs = env_u64("R42_SECONDS", 60);
    println!("host {host:?}");
    for seed in 1..=seeds {
        let o = run(host, seed, secs);
        println!(
            "seed {seed}: lowest target {} B/s, cuts {}, failure {:?}, offered {} delivered {}, worst delta wait {} ms, worst stall {} ms",
            o.lowest_target,
            o.cuts,
            o.failure,
            o.offered,
            o.delivered,
            o.worst_delta_wait_ms,
            o.worst_stall_ms
        );
        if std::env::var("R42_VERBOSE").is_ok() {
            for s in &o.seconds {
                println!("  {s}");
            }
            println!("  {:?}", o.final_stats);
        }
    }
}

/// A host shape with no stalls: frames of `frame_ms` plus up to `jitter_ms`, the R42 match.
fn frames(frame_ms: u64, jitter_ms: u64, stall_permille: u64) -> Host {
    Host {
        one_way_ms: 2,
        frame_ms,
        frame_jitter_ms: jitter_ms,
        stall_chance: stall_permille as f64 / 1_000.0,
        stall_ms: 60,
        stall_side: 0,
        delta_every_ms: 50,
        delta_min: 2_000,
        delta_max: 10_000,
        chunk_every_ms: 5_000,
        chunk_bytes: 48 * 1024,
    }
}

/// R42 (ADR-10867): a lossless loopback whose endpoints read their sockets once per frame of a
/// varying length (8 to 16 ms, 16 to 20 ms, or 4 to 16 ms with a stall of up to 60 ms on one
/// frame in fifty) never starves a strategy match of 2 to 10 kB deltas twenty times a second. Per
/// shape, over seeds 1-20 of 60 s: no link fails, at most one seed has a delta waiting over a
/// second between `send` and its arrival, and the server cuts its target at most ten times in
/// all. At the base (86d51c8a0a): 17, 4 and 20 seeds of 20 had a delta waiting over a second
/// (worst 13.7, 3.1 and 21.5 s) with 90, 26 and 120 cuts: the round-trip gradient read the
/// endpoints' read phase as a growing queue, each cut held growth under the game's own rate for
/// 15 s, and a start after an idle second read the game's rate from a window mostly idle.
#[test]
fn a_jittery_lossless_loopback_never_starves_the_game() {
    let mut failures = Vec::new();
    for (name, host) in [
        ("8-16 ms frames", frames(8, 8, 0)),
        ("16-20 ms frames", frames(16, 4, 0)),
        ("4-16 ms frames, stalls", frames(4, 12, 20)),
    ] {
        let (mut late, mut cuts, mut worst) = (Vec::new(), 0, 0);
        for seed in 1..=20 {
            let o = run(host, seed, 60);
            if let Some(f) = &o.failure {
                failures.push(format!("{name} seed {seed}: {f}"));
            }
            if o.worst_delta_wait_ms > 1_000 {
                late.push(seed);
            }
            cuts += o.cuts;
            worst = worst.max(o.worst_delta_wait_ms);
        }
        println!("{name}: seeds with a delta over 1 s {late:?}, cuts {cuts}, worst wait {worst} ms");
        if late.len() > 1 || cuts > 10 {
            failures.push(format!(
                "{name}: seeds with a delta over 1 s {late:?}, {cuts} cuts, worst wait {worst} ms"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// R42's request (ADR-10867): `RateConfig::min_target_bytes_per_second` holds the target toward
/// a peer at or over the game's stated rate whatever the signals say. On the stall-heavy shape
/// the default controller still cuts (1-4 ms frames, a stall of up to 60 ms on one frame in
/// twenty), with 256 KiB/s stated no second's target is under it and no delta waits a second.
#[test]
fn a_minimum_target_holds_whatever_the_signals_say() {
    let min = 256 * 1024;
    let mut link = LinkConfig::default();
    link.rate.min_target_bytes_per_second = min;
    for seed in 1..=10 {
        let o = run_with(frames(1, 3, 50), seed, 60, link.clone());
        assert!(o.failure.is_none(), "seed {seed}: {:?}", o.failure);
        assert!(
            o.lowest_target >= min,
            "seed {seed}: target {} under the stated minimum {min}",
            o.lowest_target
        );
        assert!(
            o.worst_delta_wait_ms <= 1_000,
            "seed {seed}: a delta waited {} ms",
            o.worst_delta_wait_ms
        );
    }
}
