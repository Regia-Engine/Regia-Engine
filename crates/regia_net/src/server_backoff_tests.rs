// SPDX-License-Identifier: MPL-2.0
//! Server tests for the per-source wrong-password backoff and for `NetServer::skip_ticks`
//! (ADR-14597).

use super::*;
use crate::client::{ClientConfig, ClientEnd, ClientState, NetClient};
use crate::socket::{LoopbackNet, LoopbackSocket};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy)]
struct Mini;

impl NetGame for Mini {
    const GAME_ID: &'static str = "partner-game";
    const PROTOCOL_VERSION: u32 = 1;
    type JoinData = ();
    type Input = u8;
    type Message = Vec<u8>;
}

type Server = NetServer<Mini, LoopbackSocket>;
type Client = NetClient<Mini, LoopbackSocket>;

const PASSWORD: &str = "sesame";

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7000))
}

fn v4(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], port))
}

fn v6(segments: [u16; 8], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V6(Ipv6Addr::from(segments)), port)
}

fn server(net: &LoopbackNet, crypto: CryptoMode, password: Option<&str>) -> Server {
    NetServer::with_secret(
        net.bind(server_addr()).expect("bind"),
        ServerConfig {
            crypto,
            password: password.map(str::to_owned),
            ..ServerConfig::default()
        },
        [9; 32],
    )
}

fn client(net: &LoopbackNet, from: SocketAddr, crypto: CryptoMode, password: Option<&str>) -> Client {
    NetClient::connect(
        net.bind(from).expect("bind"),
        server_addr(),
        ClientConfig {
            crypto,
            password: password.map(str::to_owned),
            ..ClientConfig::default()
        },
        &(),
    )
    .expect("fits")
}

/// Steps the server and `clients` one virtual millisecond.
fn step(server: &mut Server, clients: &mut [&mut Client], now: &mut u64) {
    *now += 1;
    for c in clients.iter_mut() {
        c.update(*now);
    }
    server.receive(*now);
    server.flush(*now);
}

/// Steps until `client` connects or ends, at most `limit_ms`.
fn settle(server: &mut Server, client: &mut Client, now: &mut u64, limit_ms: u64) {
    let end = *now + limit_ms;
    while *now < end && matches!(client.state(), ClientState::Connecting) {
        step(server, &mut [&mut *client], now);
    }
}

fn refusals(server: &mut Server) -> Vec<(SocketAddr, u32, u64)> {
    std::iter::from_fn(|| server.poll_event())
        .filter_map(|e| match e {
            ServerEvent::PasswordRefused {
                addr,
                attempts,
                retry_after_ms,
                ..
            } => Some((addr, attempts, retry_after_ms)),
            _ => None,
        })
        .collect()
}

fn denied_bad_password(client: &Client) -> bool {
    matches!(
        client.state(),
        ClientState::Ended(ClientEnd::Denied {
            reason: DenyReason::BadPassword,
            ..
        })
    )
}

/// Five wrong passwords from `froms` in turn; asserts each is denied with its event. Returns the
/// time of the last denial.
fn five_wrong(
    server: &mut Server,
    net: &LoopbackNet,
    froms: &[SocketAddr],
    crypto: CryptoMode,
    now: &mut u64,
) -> u64 {
    for (i, &from) in froms.iter().enumerate() {
        let mut c = client(net, from, crypto, Some("wrong"));
        settle(server, &mut c, now, 2_000);
        assert!(
            denied_bad_password(&c),
            "attempt {} from {from}: {:?}",
            i + 1,
            c.state()
        );
        let attempts = i as u32 + 1;
        let retry = if attempts < 5 { 0 } else { 1_000 };
        assert_eq!(
            refusals(server),
            vec![(from, attempts, retry)],
            "each wrong password is one event"
        );
    }
    *now
}

/// The sixth attempt (the right password) from `from` stays unanswered until the wait after the
/// fifth wrong one has run out, then joins on the client's own resend.
fn sixth_waits(server: &mut Server, net: &LoopbackNet, from: SocketAddr, crypto: CryptoMode, now: &mut u64) {
    let last_denial = *now;
    let refused_before = server.password_backoff_status().refused_total;
    let mut c = client(net, from, crypto, Some(PASSWORD));
    while *now < last_denial + 900 {
        step(server, &mut [&mut c], now);
        assert!(
            matches!(c.state(), ClientState::Connecting),
            "at {} ms into the wait: {:?}",
            *now - last_denial,
            c.state()
        );
    }
    assert!(
        server.password_backoff_status().refused_total > refused_before,
        "the waiting attempt was refused, not lost"
    );
    settle(server, &mut c, now, 1_000);
    assert!(c.is_connected(), "joins after the wait: {:?}", c.state());
    assert!(*now >= last_denial + 1_000, "not before the wait ran out");
    assert!(refusals(server).is_empty(), "a right password emits no refusal");
}

#[test]
fn five_wrong_passwords_make_the_sixth_attempt_wait_on_a_plain_link() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, Some(PASSWORD));
    let mut now = 0;
    let froms: Vec<_> = (0..5).map(|i| v4(2, 5000 + i)).collect();
    five_wrong(&mut s, &net, &froms, CryptoMode::Off, &mut now);
    sixth_waits(&mut s, &net, v4(2, 5100), CryptoMode::Off, &mut now);
}

#[test]
fn five_wrong_passwords_make_the_sixth_attempt_wait_on_a_sealed_link() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Required, Some(PASSWORD));
    let mut now = 0;
    let froms: Vec<_> = (0..5).map(|i| v4(2, 5000 + i)).collect();
    five_wrong(&mut s, &net, &froms, CryptoMode::Required, &mut now);
    let key_work = s.totals().handshakes_refused;
    sixth_waits(&mut s, &net, v4(2, 5100), CryptoMode::Required, &mut now);
    assert!(
        s.totals().handshakes_refused > key_work,
        "key inits during the wait are refused before key work"
    );
}

#[test]
fn rotating_through_one_ipv6_64_shares_the_wait_and_mapped_v4_is_the_v4_source() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, Some(PASSWORD));
    let mut now = 0;
    let froms: Vec<_> = (1..=5)
        .map(|i| v6([0x2001, 0xdb8, 7, 7, 0, 0, 0, i], 5000))
        .collect();
    five_wrong(&mut s, &net, &froms, CryptoMode::Off, &mut now);
    // Another /64 is another source: no wait.
    let mut other = client(
        &net,
        v6([0x2001, 0xdb8, 7, 8, 0, 0, 0, 1], 5000),
        CryptoMode::Off,
        Some(PASSWORD),
    );
    settle(&mut s, &mut other, &mut now, 200);
    assert!(other.is_connected(), "{:?}", other.state());
    sixth_waits(
        &mut s,
        &net,
        v6([0x2001, 0xdb8, 7, 7, 0xffff, 1, 2, 3], 5000),
        CryptoMode::Off,
        &mut now,
    );

    // `::ffff:10.0.0.9` and `10.0.0.9` are one source.
    let mapped: Vec<_> = (0..5)
        .map(|i| SocketAddr::new(IpAddr::V6(Ipv4Addr::new(10, 0, 0, 9).to_ipv6_mapped()), 6000 + i))
        .collect();
    five_wrong(&mut s, &net, &mapped, CryptoMode::Off, &mut now);
    sixth_waits(&mut s, &net, v4(9, 6100), CryptoMode::Off, &mut now);
}

#[test]
fn a_shared_address_waits_but_its_joined_players_play_on() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, Some(PASSWORD));
    let mut now = 0;
    // A player behind the same NAT address joined earlier.
    let mut joined = client(&net, v4(2, 4000), CryptoMode::Off, Some(PASSWORD));
    settle(&mut s, &mut joined, &mut now, 200);
    assert!(joined.is_connected());
    let _ = refusals(&mut s);
    let froms: Vec<_> = (0..5).map(|i| v4(2, 5000 + i)).collect();
    for &from in &froms {
        let mut c = client(&net, from, CryptoMode::Off, Some("wrong"));
        let end = now + 2_000;
        while now < end && matches!(c.state(), ClientState::Connecting) {
            step(&mut s, &mut [&mut c, &mut joined], &mut now);
        }
        assert!(denied_bad_password(&c));
    }
    assert_eq!(refusals(&mut s).len(), 5);
    let mut late = client(&net, v4(2, 5100), CryptoMode::Off, Some(PASSWORD));
    for _ in 0..500 {
        step(&mut s, &mut [&mut late, &mut joined], &mut now);
    }
    assert!(
        matches!(late.state(), ClientState::Connecting),
        "the shared address waits"
    );
    assert!(joined.is_connected(), "the joined player is untouched");
    assert_eq!(s.session().peers().count(), 1);
}

#[test]
fn a_right_password_clears_the_count_and_the_wait_is_forgotten() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, Some(PASSWORD));
    let mut now = 0;
    let froms: Vec<_> = (0..4).map(|i| v4(2, 5000 + i)).collect();
    five_wrong(&mut s, &net, &froms, CryptoMode::Off, &mut now);
    let mut right = client(&net, v4(2, 5050), CryptoMode::Off, Some(PASSWORD));
    settle(&mut s, &mut right, &mut now, 200);
    assert!(right.is_connected(), "{:?}", right.state());
    // The count starts over: four more wrong passwords still wait nothing.
    let froms: Vec<_> = (0..4).map(|i| v4(2, 5200 + i)).collect();
    five_wrong(&mut s, &net, &froms, CryptoMode::Off, &mut now);
    assert_eq!(s.password_backoff_status().waiting, 0);

    // A fifth sets the wait; a quiet ten minutes forgets the source.
    let mut c = client(&net, v4(2, 5300), CryptoMode::Off, Some("wrong"));
    settle(&mut s, &mut c, &mut now, 2_000);
    assert_eq!(refusals(&mut s), vec![(v4(2, 5300), 5, 1_000)]);
    assert_eq!(s.password_backoff_status().sources, 1);
    now += PasswordBackoff::default().forget_after_ms;
    let mut c = client(&net, v4(2, 5301), CryptoMode::Off, Some("wrong"));
    settle(&mut s, &mut c, &mut now, 2_000);
    assert_eq!(
        refusals(&mut s),
        vec![(v4(2, 5301), 1, 0)],
        "forgotten: the count starts over"
    );
}

#[test]
fn backoff_off_and_an_open_server_never_wait() {
    let net = LoopbackNet::new();
    let mut s: Server = NetServer::with_secret(
        net.bind(server_addr()).expect("bind"),
        ServerConfig {
            crypto: CryptoMode::Off,
            password: Some(PASSWORD.into()),
            password_backoff: PasswordBackoff::off(),
            ..ServerConfig::default()
        },
        [9; 32],
    );
    let mut now = 0;
    for i in 0..8 {
        let mut c = client(&net, v4(2, 5000 + i), CryptoMode::Off, Some("wrong"));
        settle(&mut s, &mut c, &mut now, 2_000);
        assert!(denied_bad_password(&c));
        assert_eq!(refusals(&mut s), vec![(v4(2, 5000 + i), u32::from(i) + 1, 0)]);
    }
    let mut c = client(&net, v4(2, 6000), CryptoMode::Off, Some(PASSWORD));
    settle(&mut s, &mut c, &mut now, 200);
    assert!(c.is_connected());
    assert!(!s.password_backoff_status().policy.is_on());
}

/// Steps one virtual millisecond, advancing the server's tick on its 30 Hz schedule unless
/// `stalled`: once each time the clock crosses a multiple of 100/3 ms.
fn step_ticking(server: &mut Server, clients: &mut [&mut Client], now: &mut u64, stalled: bool) {
    step(server, clients, now);
    if !stalled && *now * 3 / 100 != (*now - 1) * 3 / 100 {
        server.advance_tick(|_, _| {});
    }
}

fn tick_gap(server: &Server, client: &Client, now: u64) -> i64 {
    client.estimated_server_tick(now) as i64 - server.driver().tick() as i64
}

fn skip_ticks_reanchors(crypto: CryptoMode) {
    let net = LoopbackNet::new();
    let mut s = server(&net, crypto, None);
    let mut now = 0;
    let mut fresh = client(&net, v4(2, 5000), crypto, None);
    let mut legacy = client(&net, v4(3, 5000), crypto, None);
    legacy.legacy_tick_sync = true;
    for _ in 0..2_000 {
        step_ticking(&mut s, &mut [&mut fresh, &mut legacy], &mut now, false);
    }
    assert!(fresh.is_connected() && legacy.is_connected());
    assert!(tick_gap(&s, &fresh, now).abs() <= 1, "in step before the stall");
    // The host stalls for two seconds (a hitch, a load — no server ticks or syncs go out while
    // the host thread is blocked); the client's estimate runs on.
    for _ in 0..2_000 {
        now += 1;
        for client in [&mut fresh, &mut legacy] {
            client.receive(now);
            client.flush(now);
        }
    }
    assert!(
        tick_gap(&s, &fresh, now) > 45,
        "the estimate ran ahead: {}",
        tick_gap(&s, &fresh, now)
    );
    // It catches up by thirty ticks: still behind where the clients think it is.
    let before = s.driver().tick();
    assert_eq!(s.skip_ticks(30), before + 30);
    assert_eq!(s.driver().tick(), before + 30);
    assert_eq!(s.tick_timeline(), Some(1));
    // The skip forces a sync on the next flush; the client reads it on its next update. The
    // server stays on the skipped-to tick meanwhile.
    for _ in 0..10 {
        if fresh.clock_reanchors() == 1 {
            break;
        }
        step_ticking(&mut s, &mut [&mut fresh, &mut legacy], &mut now, true);
    }
    assert_eq!(fresh.clock_reanchors(), 1);
    assert_eq!(s.driver().tick(), before + 30);
    let gap = tick_gap(&s, &fresh, now);
    assert!(
        gap.abs() <= 1,
        "a new client is within one tick at the next sync: {gap}"
    );
    assert_eq!(legacy.clock_reanchors(), 0);
    assert!(
        tick_gap(&s, &legacy, now) > 1,
        "an old client only slews back: {}",
        tick_gap(&s, &legacy, now)
    );
    for _ in 0..1_000 {
        step_ticking(&mut s, &mut [&mut fresh, &mut legacy], &mut now, false);
    }
    assert!(tick_gap(&s, &fresh, now).abs() <= 1);
    assert!(legacy.is_connected(), "an old client still connects and stays");
    assert_eq!(fresh.clock_reanchors(), 1, "one skip, one re-anchor");
    // An old client joining after the skip connects too.
    let mut late = client(&net, v4(4, 5000), crypto, None);
    late.legacy_tick_sync = true;
    settle(&mut s, &mut late, &mut now, 1_000);
    assert!(late.is_connected(), "{:?}", late.state());
}

#[test]
fn after_skip_ticks_a_new_client_is_within_one_tick_at_the_next_sync_plain() {
    skip_ticks_reanchors(CryptoMode::Off);
}

#[test]
fn after_skip_ticks_a_new_client_is_within_one_tick_at_the_next_sync_sealed() {
    skip_ticks_reanchors(CryptoMode::Required);
}

#[test]
fn a_sync_from_before_the_skip_is_dropped() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, None);
    let mut now = 0;
    let mut c = client(&net, v4(2, 5000), CryptoMode::Off, None);
    for _ in 0..1_000 {
        step_ticking(&mut s, &mut [&mut c], &mut now, false);
    }
    // Inside the plain link's 10 s forward guard, so the client takes the skip.
    s.skip_ticks(100);
    for _ in 0..10 {
        if c.clock_reanchors() == 1 {
            break;
        }
        step_ticking(&mut s, &mut [&mut c], &mut now, true);
    }
    assert_eq!(c.clock_reanchors(), 1);
    let est = c.estimated_server_tick(now);
    // A delayed copy from timeline 0 (no byte) and one from an older timeline change nothing.
    let mut w = WireWriter::new();
    w.u64(10);
    w.u32(0);
    let stale = w.finish();
    let mut w = WireWriter::new();
    w.u64(10);
    w.u32(0);
    w.u8(0);
    let older = w.finish();
    for body in [stale, older] {
        let mut r = WireReader::new(&body);
        let tick = r.u64().expect("tick");
        let _ = r.u32();
        let timeline = r.u8().ok();
        c.on_tick_sync(tick, timeline, now);
        assert_eq!(c.estimated_server_tick(now), est);
    }
    assert_eq!(c.clock_reanchors(), 1);
}

/// Steps until `client` has re-anchored `count` times, at most ten virtual milliseconds, with the
/// server's tick standing still.
fn until_reanchored(server: &mut Server, client: &mut Client, now: &mut u64, count: u64) {
    for _ in 0..10 {
        if client.clock_reanchors() == count {
            return;
        }
        step_ticking(server, &mut [&mut *client], now, true);
    }
}

#[test]
fn a_client_that_missed_more_skips_than_the_timeline_window_still_reanchors() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, None);
    let mut now = 0;
    let mut c = client(&net, v4(2, 5000), CryptoMode::Off, None);
    for _ in 0..1_000 {
        step_ticking(&mut s, &mut [&mut c], &mut now, false);
    }
    s.skip_ticks(30);
    until_reanchored(&mut s, &mut c, &mut now, 1);
    assert_eq!(c.clock_reanchors(), 1);
    let first = s.driver().tick();
    // 200 skips between two syncs the client reads: the one-byte timeline moves past the
    // wrapping window of 127 that tells a newer timeline from an older one.
    for _ in 0..199 {
        s.skip_ticks(0);
    }
    s.skip_ticks(30);
    assert_eq!(s.tick_timeline(), Some(201));
    until_reanchored(&mut s, &mut c, &mut now, 2);
    assert_eq!(c.clock_reanchors(), 2, "the far newer timeline re-anchors");
    let gap = tick_gap(&s, &c, now);
    assert!(gap.abs() <= 1, "within one tick after the skip: {gap}");
    // A delayed sync from the first timeline reads as 56 timelines newer through the wrap, but
    // its tick is from before the current timeline began.
    let est = c.estimated_server_tick(now);
    c.on_tick_sync(first - 5, Some(1), now);
    assert_eq!(c.estimated_server_tick(now), est, "the old sync moves nothing");
    assert_eq!(c.clock_reanchors(), 2);
    for _ in 0..1_000 {
        step_ticking(&mut s, &mut [&mut c], &mut now, false);
    }
    assert!(tick_gap(&s, &c, now).abs() <= 1, "later syncs are still read");
}

#[test]
fn net_status_reports_the_tick_timeline_and_the_reanchors() {
    let net = LoopbackNet::new();
    let mut s = server(&net, CryptoMode::Off, None);
    let mut now = 0;
    let mut c = client(&net, v4(2, 5000), CryptoMode::Off, None);
    for _ in 0..1_000 {
        step_ticking(&mut s, &mut [&mut c], &mut now, false);
    }
    assert_eq!(s.status().tick_timeline, None, "no skip yet");
    assert_eq!(c.status().tick_timeline, None);
    let timing = c.status().input_timing.expect("connected");
    assert_eq!(timing.clock_reanchors, 0);
    s.skip_ticks(30);
    until_reanchored(&mut s, &mut c, &mut now, 1);
    assert_eq!(s.status().tick_timeline, Some(1));
    assert_eq!(
        c.status().tick_timeline,
        Some(1),
        "the client follows the server's timeline"
    );
    let timing = c.status().input_timing.expect("connected");
    assert_eq!(timing.clock_reanchors, 1);
}
