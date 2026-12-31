// SPDX-License-Identifier: MPL-2.0
//! A dedicated session server through a compressed public session: seeded clients join, play,
//! leave, suspend and come back, suspend and never return, or vanish without a goodbye, while the
//! level rotates. Every per-connection table of the server (`NetSession::table_sizes`) must follow
//! the live and held peers: it stays under a bound that does not grow with the total of joins, and
//! once every client is gone and every hold window has passed, each table is back to zero.
//!
//! Time is the host's test clock and the clients' manual clocks; nothing sleeps. The default run is
//! a few minutes of server time. `REGIA_NET_LONGRUN_MINUTES` stretches it (a multi-hour session in
//! compressed time), and `REGIA_NET_LONGRUN_OUT` names a CSV file that gets one row per sampled
//! minute: heap live bytes, RSS, open descriptors, threads and every table count.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use regia_net::CryptoMode;
use regia_net::server_host::config::CliOverrides;
use regia_net::server_host::{ExitCode, HostClock, HostTransport, ServerHost, SessionOnlyGame, TestClock};
use regia_net::session::NetSession;
use regia_net::session::NetTables;
use regia_net::session::lifecycle::{ClientSessionState, SessionSettings};
use regia_net::session::net_session::{ConnectOptions, ConnectTarget};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Server ticks per simulated minute at `tick_hz = 60`.
const TICKS_PER_MINUTE: u64 = 60 * 60;
/// Most clients alive at once (joining, playing or saying goodbye).
const MAX_BOTS: usize = 6;
/// `max_players` of the server: bots plus slots held in grace.
const MAX_PLAYERS: usize = 16;
/// Ticks between join attempts.
const SPAWN_EVERY: u64 = 45;
/// Ticks of quiet after the last client: past the silence timeout, the reconnect grace (60 s), the
/// transport's resume hold and the admitted-nonce window.
const QUIET_TICKS: u64 = 3 * TICKS_PER_MINUTE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Plays, then quits with a goodbye.
    Leave,
    /// Plays, suspends, and never comes back: the server holds the slot for the grace.
    SuspendExpire,
    /// Plays, suspends, reconnects with its token inside the grace, plays, quits.
    SuspendResume,
    /// Plays, then goes silent with no goodbye: the server times it out and holds it dormant.
    Vanish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Joining { deadline: u64 },
    Playing { until: u64 },
    Suspended { until: u64 },
    Rejoining { deadline: u64 },
    Leaving { until: u64 },
}

struct Bot {
    session: NetSession,
    kind: Kind,
    stage: Stage,
    resumed: bool,
}

/// xorshift64*: a seeded stream for the schedule.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo).max(1)
    }
}

#[derive(Debug, Default)]
struct Totals {
    joins: u64,
    resumes: u64,
    refused: u64,
    rotations: u64,
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(&format!("regia_host_longrun_{tag}"))
}

fn server_toml() -> String {
    format!(
        r#"
format_version = 1
[server]
name = "Longrun"
bind = "127.0.0.1"
port = 7790
max_players = {MAX_PLAYERS}
tick_hz = 60
[levels]
rotation = ["levels/a.level.ron", "levels/b.level.ron"]
[net]
encryption = "required"
identity_file = "server.key"
[status]
enabled = false
[logs]
dir = "logs"
"#
    )
}

fn host(dir: &Path, clock: &TestClock) -> ServerHost {
    std::fs::write(dir.join("server.toml"), server_toml()).expect("server.toml");
    let cli = CliOverrides::parse(&[]).expect("cli");
    ServerHost::new(dir, cli, Box::new(|_| None), Box::new(clock.clone())).expect("config")
}

fn connect(bot: &mut NetSession, game: &SessionOnlyGame, resume: bool) {
    bot.connect(
        ConnectTarget::Address(game.session.local_addr().expect("server bound")),
        ConnectOptions {
            server_key: game.session.server_key(),
            resume,
            ..ConnectOptions::default()
        },
    )
    .expect("connect");
}

fn now_ms(clock: &TestClock) -> u64 {
    u64::try_from(clock.now().as_millis()).unwrap_or(u64::MAX)
}

/// Every table count of `t` by name, in a fixed order (the CSV columns and the failure messages).
fn table_rows(t: &NetTables) -> Vec<(&'static str, usize)> {
    let s = &t.session;
    let mut rows = vec![
        ("session.peers", s.peers),
        ("session.pending_links", s.pending_links),
        ("session.links", s.links),
        ("session.replaced_links", s.replaced_links),
        ("session.link_tickets", s.link_tickets),
        ("session.peer_tickets", s.peer_tickets),
        ("session.outgoing", s.outgoing),
        ("session.closing", s.closing),
        ("session.quiet_closes", s.quiet_closes),
        ("session.events", s.events),
        ("session.admin_queue", s.admin_queue),
        ("session.auth_strike_blocks", s.auth_strike_blocks),
        ("deferred_links", t.deferred_links),
        ("quiet_links", t.quiet_links),
        ("loopback_clients", t.loopback_clients),
        ("players", t.players),
        ("join_snapshots", t.join_snapshots),
    ];
    if let Some(x) = &t.transport {
        rows.extend([
            ("transport.conns", x.conns),
            ("transport.session_peers", x.session_peers),
            ("transport.tick_peers", x.tick_peers),
            ("transport.tokens", x.tokens),
            ("transport.handshakes", x.handshakes),
            ("transport.early_inputs", x.early_inputs),
            ("transport.send_governors", x.send_governors),
            ("transport.dormant", x.dormant),
            ("transport.hold_claims", x.hold_claims),
            ("transport.address_holds", x.address_holds),
            ("transport.resumes", x.resumes),
            ("transport.admitted_nonces", x.admitted_nonces),
            ("transport.password_backoff", x.password_backoff),
            ("transport.events", x.events),
            ("transport.reassembly_bytes", x.reassembly_bytes),
        ]);
    }
    rows
}

/// `(VmRSS KiB, threads, open descriptors)` of this process; zero for a number the system does not give.
fn process_counters() -> (u64, u64, u64) {
    let status = regia_test_utils::regia::platform::procfs::self_status().unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let fds =
        regia_test_utils::regia::platform::process::open_descriptor_count().map_or(0, |count| count as u64);
    (field("VmRSS:"), field("Threads:"), fds)
}

struct Sampler {
    out: Option<PathBuf>,
    csv: String,
    header: bool,
}

impl Sampler {
    fn sample(&mut self, minute: u64, live: usize, totals: &Totals, tables: &NetTables) {
        let rows = table_rows(tables);
        if !self.header {
            self.csv.push_str(
                "minute,live_bots,joins,resumes,refused,rotations,heap_live_bytes,rss_kib,threads,fds",
            );
            for (name, _) in &rows {
                let _ = write!(self.csv, ",{name}");
            }
            self.csv.push('\n');
            self.header = true;
        }
        let (rss, threads, fds) = process_counters();
        let _ = write!(
            self.csv,
            "{minute},{live},{},{},{},{},{},{rss},{threads},{fds}",
            totals.joins,
            totals.resumes,
            totals.refused,
            totals.rotations,
            alloc_counter::process_live_bytes()
        );
        for (_, n) in &rows {
            let _ = write!(self.csv, ",{n}");
        }
        self.csv.push('\n');
        if let Some(path) = &self.out {
            let _ = std::fs::write(path, &self.csv);
        }
    }
}

/// A table bound that holds whatever the total of joins: every bot alive plus every slot held in
/// grace, twice over for a link that is being replaced while its old one closes.
fn assert_bounded(tables: &NetTables, minute: u64) {
    let bound = 2 * (MAX_BOTS + MAX_PLAYERS);
    for (name, n) in table_rows(tables) {
        if name == "transport.reassembly_bytes" || name == "session.events" {
            continue;
        }
        assert!(
            n <= bound,
            "minute {minute}: {name} = {n} is past {bound}, the most live and held peers can use: {tables:?}"
        );
    }
}

/// Drives a server through `minutes` of churn and then `QUIET_TICKS` with no client.
fn run_churn(minutes: u64, seed: u64) -> (Totals, Sampler) {
    let dir = unique_temp_dir("churn");
    let clock = TestClock::new();
    let mut host = host(&dir, &clock);
    let mut game = SessionOnlyGame::new(NetSession::default());
    game.clock = Some(clock.clone());
    host.start(&mut game, HostTransport::UdpAnyPort).expect("start");
    let mut rng = Rng(seed | 1);
    let mut bots: Vec<Bot> = Vec::new();
    let mut totals = Totals::default();
    let mut sampler = Sampler {
        out: std::env::var_os("REGIA_NET_LONGRUN_OUT").map(PathBuf::from),
        csv: String::new(),
        header: false,
    };
    let churn_ticks = minutes * TICKS_PER_MINUTE;
    let mut tick = 0u64;
    while tick < churn_ticks + QUIET_TICKS {
        let churning = tick < churn_ticks;
        if churning && tick.is_multiple_of(SPAWN_EVERY) && bots.len() < MAX_BOTS {
            let mut session = NetSession::new(
                SessionSettings {
                    encryption: CryptoMode::Required,
                    ..SessionSettings::default()
                },
                game.session.manifest().clone(),
            );
            session.set_manual_clock(now_ms(&clock));
            connect(&mut session, &game, false);
            let kind = match rng.range(0, 4) {
                0 => Kind::Leave,
                1 => Kind::SuspendExpire,
                2 => Kind::SuspendResume,
                _ => Kind::Vanish,
            };
            bots.push(Bot {
                session,
                kind,
                stage: Stage::Joining { deadline: tick + 600 },
                resumed: false,
            });
        }
        if churning && tick > 0 && tick.is_multiple_of(4 * TICKS_PER_MINUTE) {
            host.signals().request_rotation_skip();
            totals.rotations += 1;
        }
        let now = now_ms(&clock);
        for bot in &mut bots {
            bot.session.set_manual_clock(now);
            bot.session.update();
        }
        assert_eq!(host.run_once(&mut game), None, "the host stopped at tick {tick}");
        let _ = game.session.take_server_events();
        let now = now_ms(&clock);
        let mut keep = Vec::with_capacity(bots.len());
        for mut bot in bots.drain(..) {
            bot.session.set_manual_clock(now);
            bot.session.update();
            let _ = bot.session.take_client_events();
            let state = bot.session.state();
            let next = match bot.stage {
                Stage::Joining { deadline } | Stage::Rejoining { deadline } => {
                    if state == ClientSessionState::InGame {
                        if matches!(bot.stage, Stage::Rejoining { .. }) {
                            totals.resumes += 1;
                        } else {
                            totals.joins += 1;
                        }
                        Some(Stage::Playing {
                            until: tick + rng.range(60, 900),
                        })
                    } else if matches!(state, ClientSessionState::Disconnected(_)) || tick > deadline {
                        totals.refused += 1;
                        None
                    } else {
                        Some(bot.stage)
                    }
                }
                Stage::Playing { until } => {
                    if matches!(state, ClientSessionState::Disconnected(_)) {
                        // A rotation or a server-side timeout ended it: gone.
                        None
                    } else if tick < until {
                        Some(bot.stage)
                    } else {
                        match (bot.kind, bot.resumed) {
                            (Kind::Vanish, _) => None,
                            (Kind::SuspendExpire, _) | (Kind::SuspendResume, false) => {
                                bot.session.suspend();
                                Some(Stage::Suspended {
                                    until: tick + rng.range(30, 600),
                                })
                            }
                            _ => {
                                bot.session.disconnect();
                                Some(Stage::Leaving { until: tick + 30 })
                            }
                        }
                    }
                }
                Stage::Suspended { until } => {
                    if tick < until {
                        Some(bot.stage)
                    } else if bot.kind == Kind::SuspendResume && churning {
                        bot.session.reset();
                        connect(&mut bot.session, &game, true);
                        bot.resumed = true;
                        Some(Stage::Rejoining { deadline: tick + 600 })
                    } else {
                        None
                    }
                }
                Stage::Leaving { until } => (tick < until).then_some(bot.stage),
            };
            if let Some(stage) = next {
                bot.stage = stage;
                keep.push(bot);
            }
        }
        bots = keep;
        tick += 1;
        if tick.is_multiple_of(TICKS_PER_MINUTE) {
            let tables = game.session.table_sizes().expect("a server session");
            let minute = tick / TICKS_PER_MINUTE;
            sampler.sample(minute, bots.len(), &totals, &tables);
            assert_bounded(&tables, minute);
        }
    }
    assert!(bots.is_empty(), "every bot finished: {} left", bots.len());
    let tables = game.session.table_sizes().expect("a server session");
    let left: Vec<_> = table_rows(&tables)
        .into_iter()
        .filter(|(name, n)| *n != 0 && *name != "session.events")
        .collect();
    assert!(
        left.is_empty(),
        "after {} joins, {} resumes and {} quiet minutes every table must be empty; still held: {left:?}",
        totals.joins,
        totals.resumes,
        QUIET_TICKS / TICKS_PER_MINUTE
    );
    host.signals().request_shutdown();
    let mut code = None;
    for _ in 0..600 {
        if let Some(c) = host.run_once(&mut game) {
            code = Some(c);
            break;
        }
    }
    assert_eq!(code, Some(ExitCode::Ok));
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
    (totals, sampler)
}

/// Joins, leaves, suspends, resumes and silent drops over a compressed session: every
/// per-connection table stays under a bound that does not grow with joins, and returns to zero.
#[test]
fn churned_joins_and_leaves_return_every_table_to_the_live_count() {
    let minutes = std::env::var("REGIA_NET_LONGRUN_MINUTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(6);
    let seed = std::env::var("REGIA_NET_LONGRUN_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0x5eed_0001);
    let (totals, sampler) = run_churn(minutes, seed);
    eprintln!("{totals:?}\n{}", sampler.csv);
    assert!(
        totals.joins >= minutes * 10,
        "the schedule must churn: {totals:?}"
    );
    assert!(totals.resumes > 0, "some bots resumed: {totals:?}");
    assert!(totals.rotations > 0, "the level rotated: {totals:?}");
}
