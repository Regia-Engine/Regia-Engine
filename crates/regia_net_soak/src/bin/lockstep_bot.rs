// SPDX-License-Identifier: MPL-2.0
//! `lockstep_bot`: one process of a real-socket lockstep match (ADR-8146, ADR-11221).
//!
//! ```text
//! lockstep_bot host --port <udp port> --seats <n> --ticks <t> [--bind <ip>] [--drain-ticks <d>]
//! lockstep_bot seat --server <ip:port> --seat <i> --ticks <t> [--bind <ip>] [--mix orders|action|bots] [--seed <n>] [--inject-desync-at <tick>] [--crash-at <tick>]
//! ```
//!
//! The host is a dedicated observer: a `NetServer` on a real UDP socket, a `LockstepHost` and its
//! own simulation. Each seat is a `NetClient`, a `LockstepSeat` and a simulation. The match is a
//! fixed tick count: the host ends it so that frame `ticks - 1` is the last one, every seat steps
//! that frame, sends its last acknowledgement and votes, says goodbye and exits 0. The host then
//! drains for at most `--drain-ticks` host ticks (default 300) until every seat has left, and
//! closes; nothing waits on a sleep to line the processes up.
//!
//! The host prints one line per event (`desync <json>`, `located <tick> <voter> <first tick>`,
//! `probed <json>`), then `verdict PASS|FAIL`, an `upload` line, `done <ticks>` and its soak line
//! (`soak <json>`, `regia_net_soak::pair::HostSoak`: the crash and divergence counters' inputs). A
//! seat prints its soak line (`seat <json>`, `regia_net_soak::pair::SeatSoak`) when it finishes.
//! The host exits 0 when the match finishes, including when the verdict is `FAIL` (a desync); a
//! process that passes its deadline (the tick count plus 60 s to join plus the drain, counted on
//! its tick clock) exits 2, and so does a seat whose connection ends before the match end.
//! `--bind` defaults to `127.0.0.1` (`0.0.0.0` for a match across machines). `--mix` defaults to
//! `action`. `--seed` defaults to `0x5eed` (24301). `--inject-desync-at` perturbs that seat's
//! simulation after the tick; it exists only in a build with the `desync-inject` feature.
//! `--crash-at` ends the seat process with exit code 101 right after it steps that tick, without
//! a goodbye (the pair soak's own fault, to prove the crash counter counts).

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use regia_net::lockstep::net::{host_receive, seat_receive, send_host, send_seat};
use regia_net::lockstep::{
    HostEvent, HostRole, LockstepConfig, LockstepHost, LockstepSeat, SeatEvent, SeatId,
};
use regia_net::{
    ClientConfig, ClientEvent, NetClient, NetServer, PeerId, ServerConfig, ServerEvent, UdpTransport,
};
use regia_net_soak::impair::IP_UDP_OVERHEAD;
use regia_net_soak::lockstep::{InputMix, InputSource, LockGame, Track};
use regia_net_soak::pair::{CRASH_EXIT, DRAIN_TICKS, HOST_LINE, HostSoak, JOIN_TICKS, SEAT_LINE, SeatSoak};

/// The process's tick on its own clock: whole ticks of `rate_hz` in `elapsed`.
fn clock_tick(elapsed: Duration, rate_hz: u64) -> u64 {
    let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    ms.saturating_mul(rate_hz) / 1_000
}

/// The tick on the process's clock after which it gives up: the match, the join window and the
/// drain.
fn deadline_tick(ticks: u64, drain: u64) -> u64 {
    ticks.saturating_add(JOIN_TICKS).saturating_add(drain)
}

/// A seat list for the soak line.
fn seat_list(seats: &BTreeSet<SeatId>) -> Vec<u16> {
    seats.iter().map(|s| s.0).collect()
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn number(args: &[String], name: &str) -> Option<u64> {
    arg(args, name)?.parse().ok()
}

fn bind_ip(args: &[String]) -> Result<std::net::IpAddr, String> {
    let text = arg(args, "--bind").unwrap_or_else(|| "127.0.0.1".to_string());
    text.parse().map_err(|e| format!("--bind: {e}"))
}

fn mix_of(args: &[String]) -> Result<InputMix, String> {
    match arg(args, "--mix").as_deref() {
        None | Some("action") => Ok(InputMix::ACTION),
        Some("orders") => Ok(InputMix::ORDERS),
        Some("bots") | Some("wander-fire") => Ok(InputMix::WANDER_FIRE),
        Some(other) => Err(format!(
            "--mix {other}: expected orders, action, bots or wander-fire"
        )),
    }
}

fn seed_of(args: &[String]) -> u64 {
    number(args, "--seed").unwrap_or(0x5eed)
}

fn config() -> LockstepConfig {
    LockstepConfig {
        // A verdict by majority, without the replay round: the test wants the seat named.
        self_check: false,
        ..LockstepConfig::default()
    }
}

fn host(args: &[String]) -> Result<(), String> {
    let port = number(args, "--port").ok_or("--port")? as u16;
    let seats = number(args, "--seats").ok_or("--seats")? as u16;
    let ticks = number(args, "--ticks").ok_or("--ticks")?;
    let drain = number(args, "--drain-ticks").unwrap_or(DRAIN_TICKS);
    let addr = SocketAddr::new(bind_ip(args)?, port);
    let socket = UdpTransport::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
    let config = config();
    let rate = u64::from(config.tick_rate_hz.max(1));
    let mut server = NetServer::<LockGame, _>::new(
        socket,
        ServerConfig {
            max_peers: usize::from(seats) + 2,
            max_peers_per_ip: usize::from(seats) + 2,
            tick_rate_hz: config.tick_rate_hz,
            ..ServerConfig::default()
        },
    );
    let mut lockstep = LockstepHost::<LockGame>::new(config.clone(), HostRole::Observer);
    for seat in 0..seats {
        lockstep.add_seat(SeatId(seat));
    }
    let mut track = Track::new();
    let mut seat_of: BTreeMap<PeerId, SeatId> = BTreeMap::new();
    let mut peer_of: BTreeMap<SeatId, PeerId> = BTreeMap::new();
    let mut joined: BTreeSet<SeatId> = BTreeSet::new();
    let mut finished: BTreeSet<SeatId> = BTreeSet::new();
    let mut lost: BTreeSet<SeatId> = BTreeSet::new();
    // The host-clock tick of the match end, and the last host-clock tick the drain sent on.
    let mut ended_on: Option<u64> = None;
    let mut drain_sent: Option<u64> = None;
    let mut deadline = false;
    // The sample simulation's floats need the default environment on this thread.
    regia_detsim::fpu::ensure_default_fp_env();
    let clock = Instant::now();
    let mut now: u64;
    loop {
        now = clock.elapsed().as_millis() as u64;
        let tick_now = clock_tick(clock.elapsed(), rate);
        if tick_now > deadline_tick(ticks, drain) {
            deadline = true;
            break;
        }
        server.receive(now);
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerJoined { peer, join, .. } => {
                    let seat = SeatId(join as u16);
                    seat_of.insert(peer, seat);
                    peer_of.insert(seat, peer);
                    joined.insert(seat);
                }
                ServerEvent::PeerLeft { peer, .. } => {
                    if let Some(seat) = seat_of.remove(&peer) {
                        peer_of.remove(&seat);
                        if lockstep.ended_at().is_some() {
                            finished.insert(seat);
                        } else {
                            // Gone before the end: the match goes on without it.
                            lost.insert(seat);
                            lockstep.remove_seat(seat);
                        }
                    }
                }
                ServerEvent::Message {
                    peer,
                    channel,
                    message,
                } => {
                    if let Some(seat) = seat_of.get(&peer) {
                        let _ = host_receive(&mut lockstep, *seat, channel, &message, now);
                    }
                }
                _ => {}
            }
        }
        if !lockstep.started() && peer_of.len() == usize::from(seats) {
            lockstep.start(now);
        }
        let mut built = false;
        loop {
            // The fixed tick count: frame `ticks - 1` is the last one every seat steps.
            if lockstep.started()
                && lockstep.ended_at().is_none()
                && lockstep.tick().saturating_add(1) >= ticks
            {
                lockstep.end_match();
            }
            let Some(frame) = lockstep.poll_frame(now) else {
                break;
            };
            built = true;
            track.step(&frame, config.hash_every);
            lockstep.record_state(frame.tick, &track.sim);
        }
        while let Some(event) = lockstep.poll_event() {
            match event {
                HostEvent::Desync(verdict) => {
                    let json = serde_json::to_string(&verdict).map_err(|e| e.to_string())?;
                    println!("desync {json}");
                }
                HostEvent::DesyncLocated {
                    tick,
                    voter,
                    first_diverged_tick,
                } => println!("located {tick} {voter} {first_diverged_tick}"),
                HostEvent::DesyncProbed(report) => {
                    let json = serde_json::to_string(&report).map_err(|e| e.to_string())?;
                    println!("probed {json}");
                }
                HostEvent::MatchEnded { .. } => ended_on = Some(tick_now),
                _ => {}
            }
        }
        // After the end, resend what a seat has not acknowledged once per host tick: the last
        // frames reach a seat that lost them.
        let drain_tick = ended_on.is_some() && drain_sent != Some(tick_now);
        if built || drain_tick {
            drain_sent = ended_on.map(|_| tick_now);
            send_host(
                &mut server,
                &mut lockstep,
                |seat| peer_of.get(&seat).copied(),
                now,
            );
        }
        if built || drain_tick || !lockstep.started() {
            server.flush(now);
        }
        if let Some(end) = ended_on
            && (peer_of.is_empty() || tick_now >= end.saturating_add(drain))
        {
            break;
        }
        // Yield the core between polls of the non-blocking socket; the tick clock, not this
        // pause, decides every step.
        std::thread::sleep(Duration::from_millis(1));
    }
    let status = lockstep.status(now);
    let payload = status.datagram_bytes_sent;
    let datagrams = status.datagrams_sent;
    let overhead = u64::try_from(IP_UDP_OVERHEAD).unwrap_or(28);
    let wire = payload.saturating_add(datagrams.saturating_mul(overhead));
    let elapsed = now.max(1);
    let wire_bps = wire.saturating_mul(8).saturating_mul(1_000) / elapsed;
    let verdict = if status.desyncs == 0 { "PASS" } else { "FAIL" };
    println!("verdict {verdict}");
    println!(
        "upload payload_bytes={payload} datagrams={datagrams} wire_bytes={wire} \
         elapsed_ms={elapsed} wire_bps={wire_bps} desyncs={}",
        status.desyncs
    );
    println!("done {}", lockstep.tick());
    let all: BTreeSet<SeatId> = (0..seats).map(SeatId).collect();
    let never: BTreeSet<SeatId> = all.difference(&joined).copied().collect();
    let lost_all: BTreeSet<SeatId> = lost.union(&never).copied().collect();
    let unfinished: BTreeSet<SeatId> = peer_of.keys().copied().collect();
    let soak = HostSoak {
        ticks_target: ticks,
        ticks: lockstep.tick(),
        match_end_tick: lockstep.ended_at(),
        seats,
        joined: joined.len() as u16,
        finished: seat_list(&finished),
        lost: seat_list(&lost_all),
        unfinished: seat_list(&unfinished),
        divergences: status.desyncs,
        resyncs: status.resyncs,
        checkpoints_agreed: status.checkpoints_agreed,
        hash_every: config.hash_every,
        drain_ticks: ended_on.map_or(0, |end| clock_tick(clock.elapsed(), rate).saturating_sub(end)),
        deadline,
        wire_bps,
        elapsed_ms: elapsed,
    };
    let json = serde_json::to_string(&soak).map_err(|e| e.to_string())?;
    println!("{HOST_LINE}{json}");
    // Every seat has left (or the drain is over): the goodbyes need no wait.
    server.shutdown();
    server.flush(now);
    if deadline {
        return Err(format!("host deadline at tick {}", lockstep.tick()));
    }
    Ok(())
}

#[cfg(feature = "desync-inject")]
fn inject_at(args: &[String]) -> Result<Option<u64>, String> {
    Ok(number(args, "--inject-desync-at"))
}

#[cfg(not(feature = "desync-inject"))]
fn inject_at(args: &[String]) -> Result<Option<u64>, String> {
    if arg(args, "--inject-desync-at").is_some() {
        return Err("--inject-desync-at needs a build with the desync-inject feature".into());
    }
    Ok(None)
}

#[cfg(feature = "desync-inject")]
fn perturb(track: &mut Track) {
    track.sim.perturb();
}

#[cfg(not(feature = "desync-inject"))]
fn perturb(_track: &mut Track) {}

fn seat(args: &[String]) -> Result<(), String> {
    let server: SocketAddr = arg(args, "--server")
        .ok_or("--server")?
        .parse()
        .map_err(|e| format!("--server: {e}"))?;
    let index = number(args, "--seat").ok_or("--seat")? as u16;
    let ticks = number(args, "--ticks").ok_or("--ticks")?;
    let inject = inject_at(args)?;
    let crash_at = number(args, "--crash-at");
    let mix = mix_of(args)?;
    let seed = seed_of(args);
    // `--check-flags`: the flags parse in this build; nothing is connected.
    if args.iter().any(|a| a == "--check-flags") {
        return Ok(());
    }
    let socket = UdpTransport::bind(SocketAddr::new(bind_ip(args)?, 0)).map_err(|e| format!("bind: {e}"))?;
    let config = config();
    let rate = u64::from(config.tick_rate_hz.max(1));
    let mut client = NetClient::<LockGame, _>::connect(
        socket,
        server,
        ClientConfig {
            name: format!("seat{index}"),
            ..ClientConfig::default()
        },
        &u32::from(index),
    )
    .map_err(|e| format!("connect: {e:?}"))?;
    let mut lockstep = LockstepSeat::<LockGame>::new(config.clone(), SeatId(index));
    let mut track = Track::new();
    let mut input = InputSource::new(seed, index, mix);
    let mut connected = false;
    let mut first_sent = false;
    let mut match_end: Option<u64> = None;
    regia_detsim::fpu::ensure_default_fp_env();
    let clock = Instant::now();
    loop {
        let now = clock.elapsed().as_millis() as u64;
        if clock_tick(clock.elapsed(), rate) > deadline_tick(ticks, DRAIN_TICKS) {
            return Err(format!("seat {index} deadline at tick {}", lockstep.tick()));
        }
        client.receive(now);
        while let Some(event) = client.poll_event() {
            match event {
                ClientEvent::Connected { .. } => connected = true,
                // The seat leaves after the match end; any end before it is a failure.
                ClientEvent::Ended(end) => {
                    return Err(format!(
                        "seat {index} connection ended at tick {} before the match end: {}",
                        lockstep.tick(),
                        end.as_str()
                    ));
                }
                ClientEvent::Message { channel, message } => {
                    let _ = seat_receive(&mut lockstep, channel, &message, now);
                }
                _ => {}
            }
        }
        if connected {
            if !first_sent {
                first_sent = true;
                let motion = track.sim.motion();
                let _ = lockstep.submit_input(&input.next_input_with(&motion));
            }
            while let Some(frame) = lockstep.next_frame() {
                track.step(&frame, config.hash_every);
                if inject == Some(frame.tick) {
                    perturb(&mut track);
                }
                lockstep.record_state(frame.tick, &track.sim);
                if crash_at == Some(frame.tick) {
                    // The harness's own fault: gone without a goodbye.
                    eprintln!("lockstep_bot: seat {index} --crash-at {}", frame.tick);
                    std::process::exit(CRASH_EXIT);
                }
                let motion = track.sim.motion();
                let _ = lockstep.submit_input(&input.next_input_with(&motion));
            }
            while let Some(event) = lockstep.poll_event() {
                if let SeatEvent::MatchEnded { tick } = event {
                    match_end = Some(tick);
                }
            }
            send_seat(&mut client, &mut lockstep, now);
        }
        client.flush(now);
        if match_end.is_some() {
            // The last acknowledgement and votes are out; say goodbye and report.
            client.disconnect();
            client.flush(now);
            let status = lockstep.status();
            let soak = SeatSoak {
                seat: index,
                ticks: lockstep.tick(),
                match_end_tick: match_end,
                datagrams_lost: status.datagrams_lost,
                frames_repaired: status.frames_repaired,
                elapsed_ms: now,
            };
            let json = serde_json::to_string(&soak).map_err(|e| e.to_string())?;
            println!("{SEAT_LINE}{json}");
            return Ok(());
        }
        // Yield the core between polls of the non-blocking socket; the tick clock, not this
        // pause, decides every step.
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("host") => host(&args),
        Some("seat") => seat(&args),
        _ => Err("usage: lockstep_bot host|seat ... (see the file's header)".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("lockstep_bot: {why}");
            ExitCode::from(2)
        }
    }
}
