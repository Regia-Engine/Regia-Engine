// SPDX-License-Identifier: MPL-2.0
//! The bot fleet: N headless clients on `regia_net`'s public client API, joining and leaving on a
//! [`Schedule`], each with its own conditioner (loss, latency, jitter), sending inputs at the
//! server's tick rate, and the per-run summary of what they saw.
//!
//! The fleet runs on a caller-supplied clock (`step(now_ms)`) and a socket factory, so the same
//! code drives real UDP sockets from the `net_load_bot` binary and the in-memory network in tests.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_net::prelude::*;
use regia_net::server_host::JoinPath;
use serde::{Deserialize, Serialize};

use super::addr::{AddrScope, scope};
use super::input::{BotInput, mix64};
use super::schedule::{Schedule, ScheduleAction, ScheduleEvent};
use super::stats::{Quantiles, Rss, render_table};

/// The socket type every bot's endpoint runs on: a direct socket, or the address-rewriting socket
/// of a join through a relay.
pub type BotSocket = Box<dyn DatagramSocket + Send>;

/// How long a leaving bot keeps flushing its goodbye before its endpoint is dropped.
pub const LEAVE_FLUSH_MS: u64 = 250;

/// Bytes and datagrams one bot's sockets moved (all its sessions).
#[derive(Debug, Default)]
pub struct SocketCounts {
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
}

impl SocketCounts {
    /// Bytes received.
    pub fn bytes_in(&self) -> u64 {
        self.bytes_in.load(Ordering::Relaxed)
    }

    /// Bytes sent.
    pub fn bytes_out(&self) -> u64 {
        self.bytes_out.load(Ordering::Relaxed)
    }
}

/// A socket that counts the payload bytes through it (UDP payload, without IP and UDP headers).
pub struct CountingSocket<S> {
    inner: S,
    counts: Arc<SocketCounts>,
}

impl<S> CountingSocket<S> {
    /// Wraps `inner`, adding to `counts`.
    pub fn new(inner: S, counts: Arc<SocketCounts>) -> Self {
        Self { inner, counts }
    }
}

impl<S: DatagramSocket> DatagramSocket for CountingSocket<S> {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        self.inner.send_to(bytes, dest)?;
        self.counts
            .bytes_out
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        let got = self.inner.recv_from(buf)?;
        if let Some((n, _)) = got {
            self.counts.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(got)
    }

    fn max_datagram_size(&self, dest: SocketAddr) -> usize {
        self.inner.max_datagram_size(dest)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// Where the bots connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetRoute {
    /// Straight to the server's address.
    Direct(SocketAddr),
    /// By join code through a relay, on the relay path ([`JoinPath::relay_first`]): each bot gets
    /// its own relay allocation.
    Relay {
        /// The relay's address.
        relay: SocketAddr,
        /// The server's join code.
        code: String,
    },
}

impl FleetRoute {
    /// The address the bots send to (the server, or the relay).
    pub fn target(&self) -> SocketAddr {
        match self {
            Self::Direct(addr) => *addr,
            Self::Relay { relay, .. } => *relay,
        }
    }

    /// `"direct"` or `"relay"`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Direct(_) => "direct",
            Self::Relay { .. } => "relay",
        }
    }
}

/// What a fleet runs.
#[derive(Debug, Clone)]
pub struct FleetConfig {
    /// Where the bots connect.
    pub route: FleetRoute,
    /// Bots in the whole run (ids `0..bots`, across every shard).
    pub bots: u32,
    /// This fleet's shard `(index, count)`: it runs the bots whose id modulo `count` is `index`.
    pub shard: (u32, u32),
    /// When bots join and leave.
    pub schedule: Schedule,
    /// The run's length in milliseconds; every bot leaves at the end.
    pub duration_ms: u64,
    /// Seed for the schedule's session lengths, the relay keys and the conditioners.
    pub seed: u64,
    /// The client settings every bot starts from (the fleet sets the name and the conditioner).
    pub client: ClientConfig,
    /// Bot `i`'s conditioner (loss, latency, jitter); a bot past the end of the list has none.
    pub links: Vec<ConditionerConfig>,
}

impl FleetConfig {
    /// A fleet of `bots` bots, all in one shard, direct to `server`, with default client settings.
    pub fn direct(server: SocketAddr, bots: u32, schedule: Schedule, duration_ms: u64) -> Self {
        Self {
            route: FleetRoute::Direct(server),
            bots,
            shard: (0, 1),
            schedule,
            duration_ms,
            seed: 1,
            client: ClientConfig::default(),
            links: Vec::new(),
        }
    }

    fn runs(&self, bot: u32) -> bool {
        let (index, count) = self.shard;
        count <= 1 || bot % count == index
    }
}

/// Bots shard `(index, count)` of a `bots`-bot run holds: the ids `0..bots` whose id modulo
/// `count` is `index` (the split [`Fleet`] uses).
pub fn shard_bots(bots: u32, (index, count): (u32, u32)) -> u32 {
    if count <= 1 {
        return bots;
    }
    bots / count + u32::from(index < bots % count)
}

/// One bot's line of the summary.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientRow {
    /// The bot id.
    pub bot: u32,
    /// Sessions started (joins attempted).
    pub sessions: u64,
    /// Sessions that reached `Connected`.
    pub joins: u64,
    /// Milliseconds spent connected.
    pub connected_ms: u64,
    /// UDP payload bytes received.
    pub bytes_in: u64,
    /// UDP payload bytes sent.
    pub bytes_out: u64,
    /// Inputs sent.
    pub inputs: u64,
    /// Server messages received (snapshots, for the load server).
    pub messages: u64,
    /// How the last session ended, if it did.
    pub last_end: Option<String>,
    /// The last relay route the bot's join path reported (`direct`, `direct_chosen`,
    /// `relayed`; `None` on a direct run).
    pub route: Option<String>,
}

enum Phase<G: NetGame> {
    Idle,
    Resolving {
        path: JoinPath<BotSocket>,
    },
    Playing {
        path: Option<JoinPath<BotSocket>>,
        client: NetClient<G, BotSocket>,
    },
    Leaving {
        path: Option<JoinPath<BotSocket>>,
        client: NetClient<G, BotSocket>,
        until_ms: u64,
    },
}

struct Bot<G: NetGame> {
    phase: Phase<G>,
    counts: Arc<SocketCounts>,
    session_start_ms: u64,
    connected_since: Option<u64>,
    row: ClientRow,
}

impl<G: NetGame> Bot<G> {
    fn end_connected(&mut self, now_ms: u64) {
        if let Some(since) = self.connected_since.take() {
            self.row.connected_ms += now_ms.saturating_sub(since);
        }
    }
}

/// What the fleet tallies as it runs.
#[derive(Debug, Default)]
struct Tally {
    join_latencies: Vec<u64>,
    ends: BTreeMap<String, u64>,
    refused: BTreeMap<String, u64>,
    sessions: u64,
    joined: u64,
    local_errors: u64,
    peak_connected: u32,
}

impl Tally {
    fn end(&mut self, row: &mut ClientRow, code: String, refused: bool) {
        if refused {
            *self.refused.entry(code.clone()).or_default() += 1;
        }
        *self.ends.entry(code.clone()).or_default() += 1;
        row.last_end = Some(code);
    }
}

/// The stable code of a client's end: `denied:<reason>`, `disconnected:<reason>`, or the end's own
/// code (`connect_timeout`, `closed`, ...).
pub fn end_code(end: &ClientEnd) -> String {
    match end {
        ClientEnd::Denied { reason, .. } => format!("denied:{}", reason.as_str()),
        ClientEnd::Disconnected(reason) => format!("disconnected:{}", reason.as_str()),
        other => other.as_str().to_owned(),
    }
}

/// Bot `id`'s client settings for session `session`: the template, its name, and its link's
/// conditioner reseeded per bot and session so two bots never drop the same packets.
fn bot_client_config(fleet: &FleetConfig, id: u32, session: u64) -> ClientConfig {
    let mut config = fleet.client.clone();
    config.name = format!("bot{id}");
    config.conditioner = fleet.links.get(id as usize).cloned().unwrap_or_default();
    if config.conditioner.enabled {
        config.conditioner.seed = mix64(fleet.seed ^ (u64::from(id) << 20) ^ session);
    }
    config
}

/// Makes a bot's socket (bot id in, an unconnected datagram socket out).
pub type SocketFactory = Box<dyn FnMut(u32) -> io::Result<BotSocket>>;

/// The bots of one process (or one shard).
pub struct Fleet<G: NetGame, I: BotInput<G>> {
    config: FleetConfig,
    input: I,
    factory: SocketFactory,
    events: Vec<ScheduleEvent>,
    next_event: usize,
    bots: BTreeMap<u32, Bot<G>>,
    tally: Tally,
    ended: bool,
}

impl<G: NetGame, I: BotInput<G>> Fleet<G, I> {
    /// A fleet running `config` with inputs from `input` and sockets from `factory`. Nothing
    /// connects before the first [`Self::step`].
    pub fn new(config: FleetConfig, input: I, factory: SocketFactory) -> Self {
        let events: Vec<ScheduleEvent> = config
            .schedule
            .events(config.bots, config.duration_ms, config.seed)
            .into_iter()
            .filter(|e| config.runs(e.bot))
            .collect();
        let bots = (0..config.bots)
            .filter(|b| config.runs(*b))
            .map(|b| {
                (
                    b,
                    Bot {
                        phase: Phase::Idle,
                        counts: Arc::new(SocketCounts::default()),
                        session_start_ms: 0,
                        connected_since: None,
                        row: ClientRow {
                            bot: b,
                            ..ClientRow::default()
                        },
                    },
                )
            })
            .collect();
        Self {
            config,
            input,
            factory,
            events,
            next_event: 0,
            bots,
            tally: Tally::default(),
            ended: false,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &FleetConfig {
        &self.config
    }

    /// Bots this fleet runs.
    pub fn bot_count(&self) -> usize {
        self.bots.len()
    }

    /// Bots connected now.
    pub fn connected(&self) -> u32 {
        self.bots
            .values()
            .filter(|b| matches!(&b.phase, Phase::Playing { client, .. } if client.is_connected()))
            .count() as u32
    }

    /// True once [`Self::end`] ran and every bot's goodbye has been flushed.
    pub fn is_finished(&self) -> bool {
        self.ended && self.bots.values().all(|b| matches!(b.phase, Phase::Idle))
    }

    /// Runs the schedule's events due at `now_ms`, then every bot once: relay path, receive,
    /// inputs for the ticks the client owes, send, events.
    pub fn step(&mut self, now_ms: u64) {
        while !self.ended
            && let Some(event) = self.events.get(self.next_event).copied()
            && event.at_ms <= now_ms
        {
            self.next_event += 1;
            match event.action {
                ScheduleAction::Join => self.join(event.bot, now_ms),
                ScheduleAction::Leave => self.leave(event.bot, now_ms, "left"),
            }
        }
        let ids: Vec<u32> = self.bots.keys().copied().collect();
        for id in ids {
            self.step_bot(id, now_ms);
        }
        self.tally.peak_connected = self.tally.peak_connected.max(self.connected());
    }

    /// Ends the run: every bot still in a session leaves (code `run_end`); keep stepping until
    /// [`Self::is_finished`] so the goodbyes go out.
    pub fn end(&mut self, now_ms: u64) {
        self.ended = true;
        let ids: Vec<u32> = self.bots.keys().copied().collect();
        for id in ids {
            self.leave(id, now_ms, "run_end");
        }
    }

    fn join(&mut self, id: u32, now_ms: u64) {
        let Some(bot) = self.bots.get_mut(&id) else {
            return;
        };
        if !matches!(bot.phase, Phase::Idle) {
            // A join while a session is still open: the schedule never does this (a leave comes
            // first), but a leave that is still flushing is cut short.
            bot.end_connected(now_ms);
            bot.phase = Phase::Idle;
        }
        let session = bot.row.sessions;
        bot.row.sessions += 1;
        bot.session_start_ms = now_ms;
        self.tally.sessions += 1;
        let counts = bot.counts.clone();
        let socket = match (self.factory)(id) {
            Ok(s) => Box::new(CountingSocket::new(s, counts)) as BotSocket,
            Err(e) => {
                tracing::warn!(bot = id, error = %e, "load bot: socket bind failed");
                self.tally.local_errors += 1;
                return;
            }
        };
        let config = bot_client_config(&self.config, id, session);
        let join = self.input.join_data(id);
        let Some(bot) = self.bots.get_mut(&id) else {
            return;
        };
        match &self.config.route {
            FleetRoute::Direct(server) => match NetClient::connect(socket, *server, config, &join) {
                Ok(client) => bot.phase = Phase::Playing { path: None, client },
                Err(e) => {
                    tracing::warn!(bot = id, error = %e, "load bot: connect failed");
                    self.tally.local_errors += 1;
                }
            },
            FleetRoute::Relay { relay, code } => {
                let h = mix64(self.config.seed ^ mix64(u64::from(id) << 32 | session));
                let mut key = [0u8; 16];
                key[..8].copy_from_slice(&h.to_le_bytes());
                key[8..].copy_from_slice(&mix64(h).to_le_bytes());
                match JoinPath::new(socket, *relay, code, key) {
                    Ok(path) => {
                        bot.phase = Phase::Resolving {
                            path: path.relay_first(),
                        }
                    }
                    Err(e) => {
                        tracing::warn!(bot = id, error = %e, "load bot: bad join code");
                        self.tally.local_errors += 1;
                    }
                }
            }
        }
    }

    fn leave(&mut self, id: u32, now_ms: u64, code: &str) {
        let Some(bot) = self.bots.get_mut(&id) else {
            return;
        };
        match std::mem::replace(&mut bot.phase, Phase::Idle) {
            Phase::Idle => {}
            Phase::Resolving { .. } => {
                self.tally.end(&mut bot.row, format!("{code}_before_join"), false);
            }
            Phase::Playing { path, mut client } => {
                let joined = bot.connected_since.is_some();
                client.disconnect();
                bot.end_connected(now_ms);
                let code = if joined {
                    code.to_owned()
                } else {
                    format!("{code}_before_join")
                };
                self.tally.end(&mut bot.row, code, false);
                bot.phase = Phase::Leaving {
                    path,
                    client,
                    until_ms: now_ms + LEAVE_FLUSH_MS,
                };
            }
            leaving @ Phase::Leaving { .. } => bot.phase = leaving,
        }
    }

    fn step_bot(&mut self, id: u32, now_ms: u64) {
        let Some(bot) = self.bots.get_mut(&id) else {
            return;
        };
        let tally = &mut self.tally;
        let input = &mut self.input;
        bot.phase = match std::mem::replace(&mut bot.phase, Phase::Idle) {
            Phase::Idle => Phase::Idle,
            Phase::Resolving { mut path } => {
                path.update(now_ms);
                if let Some(error) = path.error() {
                    let code = format!("relay:{}", error.code());
                    tally.end(&mut bot.row, code, true);
                    Phase::Idle
                } else if let Some(ticket) = path.ticket().cloned() {
                    match path.take_socket() {
                        Some(socket) => {
                            let session = bot.row.sessions.saturating_sub(1);
                            let mut config = bot_client_config(&self.config, id, session);
                            // An explicit pin wins; otherwise the key the host deposited with
                            // its join code.
                            config.server_key = config.server_key.or(ticket.server_key);
                            let join = input.join_data(id);
                            match NetClient::connect(
                                Box::new(socket) as BotSocket,
                                ticket.addr,
                                config,
                                &join,
                            ) {
                                Ok(client) => Phase::Playing {
                                    path: Some(path),
                                    client,
                                },
                                Err(e) => {
                                    tracing::warn!(bot = id, error = %e, "load bot: connect failed");
                                    tally.local_errors += 1;
                                    Phase::Idle
                                }
                            }
                        }
                        None => Phase::Resolving { path },
                    }
                } else {
                    Phase::Resolving { path }
                }
            }
            Phase::Playing { mut path, mut client } => {
                if let Some(p) = path.as_mut() {
                    let route = p.update(now_ms).as_str();
                    if bot.row.route.as_deref() != Some(route) {
                        bot.row.route = Some(route.to_owned());
                    }
                }
                client.receive(now_ms);
                if client.is_connected() {
                    for tick in client.due_input_ticks(now_ms) {
                        if client.send_input(tick, input.sample(id, tick)).is_ok() {
                            bot.row.inputs += 1;
                        }
                    }
                }
                client.flush(now_ms);
                let mut ended = None;
                while let Some(event) = client.poll_event() {
                    match event {
                        ClientEvent::Connected { .. } => {
                            tally
                                .join_latencies
                                .push(now_ms.saturating_sub(bot.session_start_ms));
                            tally.joined += 1;
                            bot.row.joins += 1;
                            bot.connected_since = Some(now_ms);
                        }
                        ClientEvent::Message { channel, message } => {
                            bot.row.messages += 1;
                            input.on_message(id, channel, &message);
                        }
                        ClientEvent::Ended(end) => ended = Some(end),
                        _ => {}
                    }
                }
                match ended {
                    Some(end) => {
                        let refused = bot.connected_since.is_none();
                        bot.end_connected(now_ms);
                        tally.end(&mut bot.row, end_code(&end), refused);
                        Phase::Idle
                    }
                    None => Phase::Playing { path, client },
                }
            }
            Phase::Leaving {
                mut path,
                mut client,
                until_ms,
            } => {
                if let Some(p) = path.as_mut() {
                    p.update(now_ms);
                }
                client.update(now_ms);
                while client.poll_event().is_some() {}
                if now_ms >= until_ms {
                    Phase::Idle
                } else {
                    Phase::Leaving {
                        path,
                        client,
                        until_ms,
                    }
                }
            }
        };
    }

    /// The summary so far (bot connected time counts up to `now_ms`).
    pub fn summary(&self, now_ms: u64) -> FleetSummary {
        let clients: Vec<ClientRow> = self
            .bots
            .values()
            .map(|b| {
                let mut row = b.row.clone();
                if let Some(since) = b.connected_since {
                    row.connected_ms += now_ms.saturating_sub(since);
                }
                row.bytes_in = b.counts.bytes_in();
                row.bytes_out = b.counts.bytes_out();
                row
            })
            .collect();
        let target = self.config.route.target();
        let mut summary = FleetSummary {
            kind: FLEET_SUMMARY_KIND.to_owned(),
            version: FLEET_SUMMARY_VERSION,
            route: self.config.route.name().to_owned(),
            target: target.to_string(),
            target_scope: Some(scope(target.ip())),
            schedule: self.config.schedule.name().to_owned(),
            bots: self.config.bots,
            processes: 1,
            duration_ms: self.config.duration_ms,
            sessions: self.tally.sessions,
            joined: self.tally.joined,
            refused: self.tally.refused.values().sum(),
            refused_by_reason: self.tally.refused.clone(),
            ends: self.tally.ends.clone(),
            local_errors: self.tally.local_errors,
            peak_connected: self.tally.peak_connected,
            join_latencies_ms: self.tally.join_latencies.clone(),
            clients,
            rss: Vec::new(),
            ..FleetSummary::default()
        };
        summary.recompute();
        summary
    }
}

/// [`FleetSummary::kind`].
pub const FLEET_SUMMARY_KIND: &str = "net_load_bot";
/// [`FleetSummary::version`]: bumped when a field changes meaning.
pub const FLEET_SUMMARY_VERSION: u32 = 1;

/// The bots' side of a run, as `net_load_bot --summary` writes it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetSummary {
    /// Always [`FLEET_SUMMARY_KIND`].
    pub kind: String,
    /// [`FLEET_SUMMARY_VERSION`].
    pub version: u32,
    /// `direct` or `relay`.
    pub route: String,
    /// The address the bots sent to.
    pub target: String,
    /// Where the target is.
    pub target_scope: Option<AddrScope>,
    /// The schedule's name.
    pub schedule: String,
    /// Bots in the run.
    pub bots: u32,
    /// Bot processes whose summaries were merged.
    pub processes: u32,
    /// The run's length in milliseconds.
    pub duration_ms: u64,
    /// Sessions started (one per join attempt).
    pub sessions: u64,
    /// Sessions that reached `Connected`.
    pub joined: u64,
    /// Sessions that ended before `Connected` (denied, timed out, the relay refused).
    pub refused: u64,
    /// [`Self::refused`] by end code.
    pub refused_by_reason: BTreeMap<String, u64>,
    /// Every session end by code: `left` and `run_end` for the bot's own leaves,
    /// `disconnected:<reason>` when the server ended it, `denied:<reason>`, `connect_timeout`, ...
    pub ends: BTreeMap<String, u64>,
    /// Bots by the last relay route their join path reported (empty on a direct run).
    pub routes: BTreeMap<String, u64>,
    /// Sessions that never started: a socket that would not bind, a bad join code.
    pub local_errors: u64,
    /// Most bots connected at once (per process; summed over processes when merged).
    pub peak_connected: u32,
    /// Bots in [`Self::clients`] that never reached `Connected` in any session.
    pub never_connected: u32,
    /// Bot processes that failed (crashed, or wrote no readable summary); their bots are not in
    /// [`Self::clients`] or any count.
    pub processes_failed: u32,
    /// Bots of the failed processes: `bots` minus these is the number of rows in
    /// [`Self::clients`].
    pub bots_unreported: u32,
    /// Milliseconds from the start of a session to `Connected`.
    pub join_latency_ms: Quantiles,
    /// Bytes per second each bot received while connected.
    pub down_bytes_per_s: Quantiles,
    /// Bytes per second each bot sent while connected.
    pub up_bytes_per_s: Quantiles,
    /// Bytes every bot received (UDP payload).
    pub bytes_in: u64,
    /// Bytes every bot sent (UDP payload).
    pub bytes_out: u64,
    /// Inputs sent.
    pub inputs: u64,
    /// Server messages received (snapshots, for the load server).
    pub messages: u64,
    /// Each bot process's memory at the end.
    pub rss: Vec<Rss>,
    /// Warnings printed before the run (a public target).
    pub warnings: Vec<String>,
    /// Every join latency, for merging shards exactly.
    pub join_latencies_ms: Vec<u64>,
    /// One row per bot.
    pub clients: Vec<ClientRow>,
}

impl FleetSummary {
    /// Recomputes the totals and quantiles from [`Self::clients`] and [`Self::join_latencies_ms`].
    pub fn recompute(&mut self) {
        self.clients.sort_by_key(|c| c.bot);
        let lat: Vec<f64> = self.join_latencies_ms.iter().map(|&v| v as f64).collect();
        self.join_latency_ms = Quantiles::of(&lat);
        let rate = |bytes: u64, ms: u64| (ms > 0).then(|| bytes as f64 * 1000.0 / ms as f64);
        let down: Vec<f64> = self
            .clients
            .iter()
            .filter_map(|c| rate(c.bytes_in, c.connected_ms))
            .collect();
        let up: Vec<f64> = self
            .clients
            .iter()
            .filter_map(|c| rate(c.bytes_out, c.connected_ms))
            .collect();
        self.down_bytes_per_s = Quantiles::of(&down);
        self.up_bytes_per_s = Quantiles::of(&up);
        self.bytes_in = self.clients.iter().map(|c| c.bytes_in).sum();
        self.bytes_out = self.clients.iter().map(|c| c.bytes_out).sum();
        self.inputs = self.clients.iter().map(|c| c.inputs).sum();
        self.messages = self.clients.iter().map(|c| c.messages).sum();
        self.never_connected = self.clients.iter().filter(|c| c.joins == 0).count() as u32;
        self.routes = BTreeMap::new();
        for route in self.clients.iter().filter_map(|c| c.route.as_ref()) {
            *self.routes.entry(route.clone()).or_default() += 1;
        }
    }

    /// Merges the summaries of several bot processes of one run.
    pub fn merge(parts: &[FleetSummary]) -> FleetSummary {
        let Some(first) = parts.first() else {
            return FleetSummary::default();
        };
        let mut out = FleetSummary {
            kind: first.kind.clone(),
            version: first.version,
            route: first.route.clone(),
            target: first.target.clone(),
            target_scope: first.target_scope,
            schedule: first.schedule.clone(),
            bots: first.bots,
            duration_ms: first.duration_ms,
            warnings: first.warnings.clone(),
            ..FleetSummary::default()
        };
        for p in parts {
            out.processes += p.processes.max(1);
            out.sessions += p.sessions;
            out.joined += p.joined;
            out.refused += p.refused;
            out.local_errors += p.local_errors;
            out.peak_connected += p.peak_connected;
            out.processes_failed += p.processes_failed;
            out.bots_unreported += p.bots_unreported;
            for (k, v) in &p.refused_by_reason {
                *out.refused_by_reason.entry(k.clone()).or_default() += v;
            }
            for (k, v) in &p.ends {
                *out.ends.entry(k.clone()).or_default() += v;
            }
            out.rss.extend(p.rss.iter().copied());
            out.join_latencies_ms.extend(p.join_latencies_ms.iter().copied());
            out.clients.extend(p.clients.iter().cloned());
        }
        out.recompute();
        out
    }

    /// Records bot processes that failed: their bots are counted in [`Self::bots_unreported`], so
    /// a partial summary never reads as a smaller run.
    pub fn add_failed_processes(&mut self, processes: u32, bots: u32) {
        self.processes_failed += processes;
        self.bots_unreported += bots;
    }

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
        let peak_rss = self.rss.iter().map(|r| r.peak_kib).max().unwrap_or(0);
        let mut rows = vec![
            ("route".to_owned(), format!("{} -> {}", self.route, self.target)),
            ("schedule".to_owned(), self.schedule.clone()),
            ("relay routes".to_owned(), map(&self.routes)),
            (
                "bots / processes".to_owned(),
                format!("{} / {}", self.bots, self.processes),
            ),
            (
                "sessions / joined".to_owned(),
                format!("{} / {}", self.sessions, self.joined),
            ),
            ("peak connected".to_owned(), self.peak_connected.to_string()),
            ("never connected".to_owned(), self.never_connected.to_string()),
            ("join ms p50/p95/p99/max".to_owned(), self.join_latency_ms.row(0)),
            (
                "refused joins".to_owned(),
                format!("{} ({})", self.refused, map(&self.refused_by_reason)),
            ),
            ("session ends".to_owned(), map(&self.ends)),
            ("local errors".to_owned(), self.local_errors.to_string()),
            (
                "down B/s per bot p50/p95/p99/max".to_owned(),
                self.down_bytes_per_s.row(0),
            ),
            (
                "up B/s per bot p50/p95/p99/max".to_owned(),
                self.up_bytes_per_s.row(0),
            ),
            (
                "inputs / messages".to_owned(),
                format!("{} / {}", self.inputs, self.messages),
            ),
            (
                "peak RSS per process".to_owned(),
                format!("{:.1} MiB", peak_rss as f64 / 1024.0),
            ),
        ];
        if self.processes_failed > 0 {
            rows.push((
                "FAILED processes / bots unreported".to_owned(),
                format!("{} / {}", self.processes_failed, self.bots_unreported),
            ));
        }
        render_table("net_load_bot summary", &rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_sums_counts_and_recomputes_quantiles() {
        let part = |bot: u32, lat: u64| FleetSummary {
            kind: FLEET_SUMMARY_KIND.to_owned(),
            processes: 1,
            sessions: 1,
            joined: 1,
            ends: BTreeMap::from([("run_end".to_owned(), 1)]),
            join_latencies_ms: vec![lat],
            clients: vec![ClientRow {
                bot,
                joins: 1,
                connected_ms: 1_000,
                bytes_in: 2_000 * u64::from(bot + 1),
                bytes_out: 500,
                ..ClientRow::default()
            }],
            ..FleetSummary::default()
        };
        let merged = FleetSummary::merge(&[part(1, 30), part(0, 10)]);
        assert_eq!((merged.processes, merged.sessions, merged.joined), (2, 2, 2));
        assert_eq!(merged.ends.get("run_end"), Some(&2));
        assert_eq!(
            merged.clients.iter().map(|c| c.bot).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(merged.join_latency_ms.max, 30.0);
        assert_eq!(merged.down_bytes_per_s.p50, 2_000.0);
        assert_eq!(merged.down_bytes_per_s.max, 4_000.0);
        assert_eq!(merged.bytes_in, 6_000);
        assert!(merged.table().contains("join ms"));
        assert_eq!(merged.never_connected, 0);
        assert!(!merged.table().contains("FAILED"));
    }

    #[test]
    fn shards_split_every_bot_exactly_once() {
        for bots in [1, 2, 7, 200, 201] {
            for count in 1..=9 {
                let sizes: Vec<u32> = (0..count).map(|k| shard_bots(bots, (k, count))).collect();
                assert_eq!(sizes.iter().sum::<u32>(), bots, "{bots} bots over {count}");
                for (k, &size) in sizes.iter().enumerate() {
                    let ids = (0..bots).filter(|b| b % count == k as u32).count() as u32;
                    assert_eq!(size, ids, "shard {k}/{count} of {bots}");
                }
            }
        }
    }

    #[test]
    fn bots_that_never_connect_and_failed_processes_are_counted() {
        let mut summary = FleetSummary {
            bots: 6,
            clients: vec![
                ClientRow {
                    bot: 0,
                    sessions: 2,
                    joins: 1,
                    ..ClientRow::default()
                },
                ClientRow {
                    bot: 2,
                    sessions: 3,
                    joins: 0,
                    ..ClientRow::default()
                },
            ],
            ..FleetSummary::default()
        };
        summary.recompute();
        assert_eq!(summary.never_connected, 1);
        let mut merged = FleetSummary::merge(&[summary]);
        merged.add_failed_processes(1, shard_bots(6, (1, 2)));
        assert_eq!((merged.processes_failed, merged.bots_unreported), (1, 3));
        assert_eq!(merged.never_connected, 1);
        assert!(merged.table().contains("FAILED processes / bots unreported"));
        let back: FleetSummary =
            serde_json::from_str(&serde_json::to_string(&merged).expect("serializes")).expect("parses");
        assert_eq!(back, merged);
        // A summary written before these fields existed still loads, with zeros.
        let old: FleetSummary = serde_json::from_str(r#"{"kind":"net_load_bot","version":1,"bots":4}"#)
            .expect("an older summary parses");
        assert_eq!((old.never_connected, old.processes_failed), (0, 0));
    }
}
