// SPDX-License-Identifier: MPL-2.0
//! The headless dedicated server the load bots connect to: `regia_net`'s ECS-free `NetServer`
//! running [`Army`] (units spread over the connected peers, a rotating snapshot window broadcast
//! every tick), with the measurements a stress-test rehearsal needs: frame cost per tick, peers,
//! joins and leaves by reason, refused handshakes, bandwidth per peer and memory.

use std::collections::BTreeMap;
use std::time::Instant;

use regia_net::CryptoMode;
use regia_net::prelude::*;
use regia_net::relay::RelayStatus;
use serde::{Deserialize, Serialize};

use super::game::{Army, LoadGame};
use super::stats::{Quantiles, Rss, read_rss, render_table};

/// What the load server runs.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadServerConfig {
    /// Most peers at once (joins past it are denied `full`).
    pub max_peers: usize,
    /// Simulation ticks per second.
    pub tick_rate_hz: u32,
    /// Units in the simulated army.
    pub units: u16,
    /// Units per snapshot (the window rotates so every unit is sent every few ticks).
    pub units_per_tick: u16,
    /// Encryption.
    pub crypto: CryptoMode,
}

impl Default for LoadServerConfig {
    fn default() -> Self {
        Self {
            max_peers: 256,
            tick_rate_hz: 30,
            units: 200,
            units_per_tick: 64,
            crypto: CryptoMode::Auto,
        }
    }
}

impl LoadServerConfig {
    /// The `NetServer` settings: every per-IP and handshake-rate limit off, because a rehearsal
    /// runs every bot from one or a few addresses and joins them in bursts; the peer cap stays.
    pub fn server_config(&self) -> ServerConfig {
        ServerConfig {
            max_peers: self.max_peers,
            max_peers_per_ip: 0,
            max_handshakes_per_s: 0,
            handshakes_per_ip_per_s: u32::MAX,
            pre_proof_answers_per_s: 0,
            tick_rate_hz: self.tick_rate_hz,
            crypto: self.crypto,
            ..ServerConfig::default()
        }
    }
}

/// How often the per-peer byte counters are sampled. A peer that leaves keeps its last sample, so
/// the totals miss at most this much of each session's traffic, and a session shorter than this
/// may never be sampled.
pub const PEER_SAMPLE_MS: u64 = 100;

/// The shortest sampled span that gives a peer a bytes-per-second figure (shorter spans are too
/// noisy: one snapshot more or less moves the rate by a large fraction).
pub const PEER_RATE_MIN_MS: u64 = 500;

#[derive(Debug, Clone, Copy, Default)]
struct PeerBytes {
    first_ms: u64,
    last_ms: u64,
    /// The counters at the first sample: a rate counts only the bytes between the first and the
    /// last sample, so traffic before the first sample does not inflate it.
    first_sent: u64,
    first_received: u64,
    sent: u64,
    received: u64,
    missed: u64,
}

/// The load server: a `NetServer` running [`Army`] on a fixed tick clock.
pub struct LoadServer<S: DatagramSocket> {
    net: NetServer<LoadGame, S>,
    config: LoadServerConfig,
    clock: TickClock,
    army: Army,
    started_ms: Option<u64>,
    last_ms: u64,
    last_sample_ms: u64,
    tick_ms: Vec<f64>,
    catch_up_frames: u64,
    ticks: u64,
    snapshot_bytes: u64,
    joins: u64,
    peers_now: usize,
    peak_peers: usize,
    left: BTreeMap<String, u64>,
    rejected: BTreeMap<String, u64>,
    password_refused: u64,
    peers: BTreeMap<u32, PeerBytes>,
    relay: Option<RelayStatus>,
}

impl<S: DatagramSocket> LoadServer<S> {
    /// A server on `socket`; `secret` fixes the server key (otherwise a fresh one).
    pub fn new(socket: S, config: LoadServerConfig, secret: Option<[u8; 32]>) -> Self {
        let server_config = config.server_config();
        let net = match secret {
            Some(s) => NetServer::with_secret(socket, server_config, s),
            None => NetServer::new(socket, server_config),
        };
        let army = Army::new(usize::from(config.units), usize::from(config.units_per_tick));
        Self {
            net,
            clock: TickClock::new(config.tick_rate_hz.max(1), 4),
            config,
            army,
            started_ms: None,
            last_ms: 0,
            last_sample_ms: 0,
            tick_ms: Vec::new(),
            catch_up_frames: 0,
            ticks: 0,
            snapshot_bytes: 0,
            joins: 0,
            peers_now: 0,
            peak_peers: 0,
            left: BTreeMap::new(),
            rejected: BTreeMap::new(),
            password_refused: 0,
            peers: BTreeMap::new(),
            relay: None,
        }
    }

    /// The `NetServer` (for its key, relay registration and status).
    pub fn net(&self) -> &NetServer<LoadGame, S> {
        &self.net
    }

    /// The `NetServer`, mutably.
    pub fn net_mut(&mut self) -> &mut NetServer<LoadGame, S> {
        &mut self.net
    }

    /// Peers connected now.
    pub fn peers(&self) -> usize {
        self.peers_now
    }

    /// Ticks simulated so far.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Joins so far.
    pub fn joins(&self) -> u64 {
        self.joins
    }

    /// Records the relay's status for the summary.
    pub fn set_relay_status(&mut self, status: RelayStatus) {
        self.relay = Some(status);
    }

    /// One frame at `now_ms`: receive, simulate and broadcast every tick due, send, events. The
    /// wall time of a frame that ran at least one tick is one `tick_ms` sample.
    pub fn step(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("load_server_step").entered();
        let started = *self.started_ms.get_or_insert(now_ms);
        let elapsed = now_ms.saturating_sub(self.last_ms.max(started));
        self.last_ms = now_ms;
        let begin = Instant::now();
        self.net.receive(now_ms);
        let due = self.clock.advance(elapsed);
        for _ in 0..due {
            let army = &mut self.army;
            let mut stepped = None;
            self.net.advance_tick(|tick, inputs| {
                army.step(tick, inputs);
                stepped = Some(tick);
            });
            if let Some(tick) = stepped {
                let snapshot = self.army.snapshot(tick);
                self.snapshot_bytes = snapshot.len() as u64;
                // A full send queue for one peer is that peer's problem; the tick goes on.
                let _ = self.net.broadcast(Channel::Unreliable, &snapshot);
                self.ticks += 1;
            }
        }
        self.net.flush(now_ms);
        if due > 0 {
            self.tick_ms.push(begin.elapsed().as_secs_f64() * 1000.0);
        }
        if due > 1 {
            self.catch_up_frames += 1;
        }
        self.drain_events();
        if now_ms.saturating_sub(self.last_sample_ms) >= PEER_SAMPLE_MS {
            self.last_sample_ms = now_ms;
            self.sample_peers(now_ms);
        }
    }

    fn drain_events(&mut self) {
        let mut roster_changed = false;
        while let Some(event) = self.net.poll_event() {
            match event {
                ServerEvent::PeerJoined { .. } => {
                    self.joins += 1;
                    self.peers_now += 1;
                    roster_changed = true;
                }
                ServerEvent::PeerLeft { reason, .. } => {
                    *self.left.entry(reason.as_str().to_owned()).or_default() += 1;
                    self.peers_now = self.peers_now.saturating_sub(1);
                    roster_changed = true;
                }
                ServerEvent::Rejected { kind, .. } => {
                    *self.rejected.entry(kind.as_str().to_owned()).or_default() += 1;
                }
                ServerEvent::PasswordRefused { .. } => self.password_refused += 1,
                _ => {}
            }
        }
        self.peak_peers = self.peak_peers.max(self.peers_now);
        if roster_changed {
            let peers: Vec<PeerId> = self.net.peer_rows().iter().map(|r| PeerId(r.id)).collect();
            self.army.assign(&peers);
        }
    }

    fn sample_peers(&mut self, now_ms: u64) {
        for row in self.net.peer_rows() {
            let entry = self.peers.entry(row.id).or_insert(PeerBytes {
                first_ms: now_ms,
                first_sent: row.link.bytes_sent,
                first_received: row.link.bytes_received,
                ..PeerBytes::default()
            });
            entry.last_ms = now_ms;
            entry.sent = row.link.bytes_sent;
            entry.received = row.link.bytes_received;
            entry.missed = row.missed_input_ticks;
        }
    }

    /// The summary so far.
    pub fn summary(&mut self, now_ms: u64) -> ServerSummary {
        self.sample_peers(now_ms);
        let rate = |bytes: u64, p: &PeerBytes| {
            let ms = p.last_ms.saturating_sub(p.first_ms);
            (ms >= PEER_RATE_MIN_MS).then(|| bytes as f64 * 1000.0 / ms as f64)
        };
        let down: Vec<f64> = self
            .peers
            .values()
            .filter_map(|p| rate(p.sent.saturating_sub(p.first_sent), p))
            .collect();
        let up: Vec<f64> = self
            .peers
            .values()
            .filter_map(|p| rate(p.received.saturating_sub(p.first_received), p))
            .collect();
        let totals = self.net.totals();
        ServerSummary {
            kind: SERVER_SUMMARY_KIND.to_owned(),
            version: SERVER_SUMMARY_VERSION,
            tick_rate_hz: self.config.tick_rate_hz,
            duration_ms: now_ms.saturating_sub(self.started_ms.unwrap_or(now_ms)),
            ticks: self.ticks,
            tick_ms: Quantiles::of(&self.tick_ms),
            tick_budget_ms: 1000.0 / f64::from(self.config.tick_rate_hz.max(1)),
            catch_up_frames: self.catch_up_frames,
            max_peers: self.config.max_peers,
            peers_now: self.peers_now,
            peak_peers: self.peak_peers,
            joins: self.joins,
            left_by_reason: self.left.clone(),
            rejected_by_kind: self.rejected.clone(),
            password_refused: self.password_refused,
            handshakes_refused: self.net.handshakes_refused(),
            denied: totals.denied,
            units: self.config.units,
            snapshot_bytes: self.snapshot_bytes,
            down_bytes_per_s: Quantiles::of(&down),
            up_bytes_per_s: Quantiles::of(&up),
            bytes_sent: self.peers.values().map(|p| p.sent).sum(),
            bytes_received: self.peers.values().map(|p| p.received).sum(),
            missed_input_ticks: self.peers.values().map(|p| p.missed).sum(),
            rss: read_rss(),
            relay: self.relay.clone(),
        }
    }
}

/// [`ServerSummary::kind`].
pub const SERVER_SUMMARY_KIND: &str = "net_load_server";
/// [`ServerSummary::version`]: bumped when a field changes meaning.
pub const SERVER_SUMMARY_VERSION: u32 = 1;

/// The server's side of a run, as `net_load_server --summary` writes it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSummary {
    /// Always [`SERVER_SUMMARY_KIND`].
    pub kind: String,
    /// [`SERVER_SUMMARY_VERSION`].
    pub version: u32,
    /// Ticks per second.
    pub tick_rate_hz: u32,
    /// Milliseconds from the first frame to the summary.
    pub duration_ms: u64,
    /// Ticks simulated.
    pub ticks: u64,
    /// Wall milliseconds of each frame that ran a tick: receive, simulate, broadcast, send.
    pub tick_ms: Quantiles,
    /// The tick period in milliseconds: a `tick_ms` above it means the server fell behind.
    pub tick_budget_ms: f64,
    /// Frames that had to run more than one tick to catch up.
    pub catch_up_frames: u64,
    /// The peer cap.
    pub max_peers: usize,
    /// Peers connected at the end.
    pub peers_now: usize,
    /// Most peers connected at once.
    pub peak_peers: usize,
    /// Peers that joined.
    pub joins: u64,
    /// Peers that left, by reason (`left`, `timeout`, ...).
    pub left_by_reason: BTreeMap<String, u64>,
    /// Handshakes the server refused, by kind (`full`, `version`, ...).
    pub rejected_by_kind: BTreeMap<String, u64>,
    /// Joins refused for a wrong password.
    pub password_refused: u64,
    /// Handshakes refused before a peer existed (rate limits, bad cookies).
    pub handshakes_refused: u64,
    /// Datagrams dropped by the inbound filter.
    pub denied: u64,
    /// Units in the army.
    pub units: u16,
    /// Bytes of the last snapshot message.
    pub snapshot_bytes: u64,
    /// Bytes per second the server sent each peer, between that peer's first and last counter
    /// sample (peers sampled over less than [`PEER_RATE_MIN_MS`] are left out).
    pub down_bytes_per_s: Quantiles,
    /// Bytes per second each peer sent the server, over the same span.
    pub up_bytes_per_s: Quantiles,
    /// Bytes sent to every peer: the link layer's count of connection bodies, without the per-packet
    /// header.
    pub bytes_sent: u64,
    /// Bytes received from every peer, counted like `bytes_sent`.
    pub bytes_received: u64,
    /// Ticks simulated without a peer's input, summed over peers.
    pub missed_input_ticks: u64,
    /// Server process memory at the end.
    pub rss: Option<Rss>,
    /// The relay's status at the end, for a run through a relay this process hosted.
    pub relay: Option<RelayStatus>,
}

impl ServerSummary {
    /// The short text table.
    pub fn table(&self) -> String {
        let map = |m: &BTreeMap<String, u64>| {
            if m.is_empty() {
                "none".to_owned()
            } else {
                m.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        let mut rows = vec![
            (
                "ticks @ rate".to_owned(),
                format!(
                    "{} @ {} Hz over {:.1} s",
                    self.ticks,
                    self.tick_rate_hz,
                    self.duration_ms as f64 / 1000.0
                ),
            ),
            (
                "tick ms p50/p95/p99/max".to_owned(),
                format!("{} (budget {:.1})", self.tick_ms.row(3), self.tick_budget_ms),
            ),
            ("catch-up frames".to_owned(), self.catch_up_frames.to_string()),
            (
                "peers now / peak / cap".to_owned(),
                format!("{} / {} / {}", self.peers_now, self.peak_peers, self.max_peers),
            ),
            ("joins".to_owned(), self.joins.to_string()),
            ("left".to_owned(), map(&self.left_by_reason)),
            ("rejected".to_owned(), map(&self.rejected_by_kind)),
            (
                "handshakes refused / denied".to_owned(),
                format!("{} / {}", self.handshakes_refused, self.denied),
            ),
            (
                "snapshot".to_owned(),
                format!("{} units, {} B", self.units, self.snapshot_bytes),
            ),
            (
                "down B/s per peer p50/p95/p99/max".to_owned(),
                self.down_bytes_per_s.row(0),
            ),
            (
                "up B/s per peer p50/p95/p99/max".to_owned(),
                self.up_bytes_per_s.row(0),
            ),
            (
                "missed input ticks".to_owned(),
                self.missed_input_ticks.to_string(),
            ),
        ];
        if let Some(rss) = self.rss {
            rows.push((
                "RSS / peak".to_owned(),
                format!(
                    "{:.1} / {:.1} MiB",
                    rss.rss_kib as f64 / 1024.0,
                    rss.peak_kib as f64 / 1024.0
                ),
            ));
        }
        if let Some(relay) = &self.relay {
            rows.push((
                "relay allocations / forwarded".to_owned(),
                format!("{} / {}", relay.allocations, relay.forwarded),
            ));
        }
        render_table("net_load_server summary", &rows)
    }
}
