// SPDX-License-Identifier: MPL-2.0
//! `net_core_listen`: one ECS-free simulation running as a listen server (host plays in-process
//! at zero latency with no double simulation) or as a dedicated headless server.
//!
//! In listen mode the host's player is the server's local seat (`NetServer::enable_local_seat`,
//! ADR-16182): it takes one of the same `max_peers` slots a dedicated server offers, is a peer in
//! the session, and its input goes in with `push_local_input`. One bot plays as a `NetClient` over
//! the in-process side of a `HybridSocket`, next to the remote clients on the socket's remote side.
//!
//! ```text
//! cargo run -p regia_net --no-default-features --example net_core_listen
//! cargo run -p regia_net --no-default-features --example net_core_listen -- dedicated
//! ```

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::process::ExitCode;

use glam::Vec3;
use regia_net::external_replication::{
    ExternalAck, ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource,
    InterpolatorConfig,
};
use regia_net::prelude::*;
use regia_net::{FieldDef, FieldKind, FieldValue, HybridSocket, LoopbackSocket, NetTick, SnapshotSchema};

const STEP_MS: u64 = 10;
const TAG_SNAP: u8 = 0;
const TAG_ACK: u8 = 1;

/// Hosting mode for the shared simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    /// Host plays in-process as the local seat `PeerId::SERVER` with zero latency and reads `Sim`
    /// directly; one in-process bot client joins through the `HybridSocket`.
    Listen,
    /// Headless authoritative server; every player is a remote `NetClient`.
    Dedicated,
}

/// ECS-free game definition shared by listen and dedicated modes.
pub struct SharedGame;
impl NetGame for SharedGame {
    type Message = Vec<u8>;
    type Input = i32;
    type JoinData = ();
    const GAME_ID: &'static str = "example.net_core_listen";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Authoritative simulation owned outside any ECS.
#[derive(Debug, Default)]
pub struct Sim {
    /// X position per player (`PeerId::SERVER` is the local host player in listen mode).
    pub positions: BTreeMap<PeerId, i32>,
    /// Total ticks stepped (equals requested ticks in both modes: no double simulation).
    pub steps: u64,
}

impl Sim {
    /// Steps one authoritative tick from the gathered per-peer inputs.
    pub fn step(&mut self, inputs: &TickInputs<i32>) {
        self.steps += 1;
        for (peer, stride) in inputs {
            *self.positions.entry(*peer).or_insert(0) += *stride;
        }
    }
}

impl ExternalSource<u32> for Sim {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::I32(
            self.positions.get(&PeerId(key)).copied().unwrap_or(0),
        ));
    }
}

/// Summary of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    /// Mode that ran.
    pub mode: HostMode,
    /// Authoritative simulation step count.
    pub sim_steps: u64,
    /// Authoritative positions by peer id.
    pub positions: BTreeMap<PeerId, i32>,
    /// Host's direct zero-latency position in listen mode (`None` in dedicated mode).
    pub local_host_pos: Option<i32>,
    /// Positions each remote client reconstructed via `ExternalInterpolator`.
    pub remote_views: Vec<BTreeMap<PeerId, i32>>,
    /// Positions the in-process bot client reconstructed (`None` in dedicated mode).
    pub bot_view: Option<BTreeMap<PeerId, i32>>,
    /// The bot's peer id (`None` in dedicated mode).
    pub bot: Option<PeerId>,
    /// Peers in the server's session at the end: remote clients, the bot and the local seat.
    pub session_peers: usize,
    /// Snapshots the server sent the local seat (always 0: the host reads `Sim` directly, and
    /// replication only targets clients).
    pub seat_messages: usize,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn schema() -> Result<SnapshotSchema, String> {
    SnapshotSchema::new(vec![FieldDef::new("x", FieldKind::I32)]).map_err(err)
}

fn tag(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(kind);
    out.extend_from_slice(body);
    out
}

fn drain_client(
    c: &mut NetClient<SharedGame, LoopbackSocket>,
    interp: &mut ExternalInterpolator<u32>,
    ack: bool,
) {
    while let Some(ev) = c.poll_event() {
        if let ClientEvent::Message { message, .. } = ev
            && message.first() == Some(&TAG_SNAP)
            && interp.receive(&message[1..]).is_ok()
            && ack
            && let Some(a) = interp.ack()
        {
            let _ = c.send(Channel::Unreliable, &tag(TAG_ACK, &a.to_bytes()));
        }
    }
}

/// Runs the shared `Sim` in `mode` with `remotes` remote clients for `ticks` ticks.
pub fn run(mode: HostMode, remotes: usize, ticks: u64) -> Result<RunReport, String> {
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([127, 0, 0, 1], 7778));
    // The remote side stands in for UDP; the in-process side carries the bot.
    let socket = HybridSocket::new(net.bind(addr).map_err(err)?).map_err(err)?;
    let (local_endpoint, bot_socket) = (socket.local_endpoint(), socket.bind_local_client().map_err(err)?);
    let mut server: NetServer<SharedGame, _> =
        NetServer::with_secret(socket, ServerConfig::default(), [9; 32]);
    if mode == HostMode::Listen {
        server
            .enable_local_seat(PeerId::SERVER, "host", ())
            .map_err(err)?;
    }
    let bots = usize::from(mode == HostMode::Listen);
    let (mut clients, mut interps) = (
        Vec::with_capacity(remotes + bots),
        Vec::with_capacity(remotes + bots),
    );
    let mut endpoints = Vec::with_capacity(remotes + bots);
    for k in 0..remotes {
        endpoints.push((
            format!("remote{k}"),
            net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).map_err(err)?,
            addr,
        ));
    }
    if bots > 0 {
        endpoints.push(("bot".to_owned(), bot_socket, local_endpoint));
    }
    for (name, sock, to) in endpoints {
        let cfg = ClientConfig {
            name,
            ..ClientConfig::default()
        };
        clients.push(NetClient::<SharedGame, _>::connect(sock, to, cfg, &()).map_err(err)?);
        interps.push(ExternalInterpolator::<u32>::new(
            schema()?,
            InterpolatorConfig::default(),
        ));
    }
    let mut now = 0u64;
    for _ in 0..300 {
        if clients.iter().all(NetClient::is_connected) {
            break;
        }
        now += STEP_MS;
        clients.iter_mut().for_each(|c| c.update(now));
        server.update(now);
    }
    if !clients.iter().all(NetClient::is_connected) {
        return Err("remote clients failed to connect".into());
    }
    let mut rep = ExternalReplication::<u32>::new(schema()?, ExternalConfig::default()).map_err(err)?;
    for c in &clients {
        let peer = c.peer_id().ok_or("missing peer id")?;
        rep.add_client(peer).map_err(err)?;
        rep.set_viewpoints(peer, &[Vec3::ZERO]).map_err(err)?;
    }
    let (mut sim, mut clock, mut packets, mut ran) = (
        Sim::default(),
        TickClock::new(server.config().tick_rate_hz, 4),
        Vec::new(),
        0u64,
    );
    while ran < ticks {
        now += STEP_MS;
        for (k, (c, interp)) in clients.iter_mut().zip(&mut interps).enumerate() {
            c.receive(now);
            let stride = if k >= remotes {
                3
            } else if k.is_multiple_of(2) {
                1
            } else {
                -1
            };
            for t in c.due_input_ticks(now) {
                let _ = c.send_input(t, stride);
            }
            drain_client(c, interp, true);
            c.flush(now);
        }
        server.receive(now);
        while let Some(ev) = server.poll_event() {
            if let ServerEvent::Message { peer, message, .. } = ev
                && message.first() == Some(&TAG_ACK)
                && let Some(ack) = ExternalAck::from_bytes(&message[1..])
            {
                let _ = rep.ack(peer, ack);
            }
        }
        for _ in 0..clock.advance(STEP_MS) {
            if ran >= ticks {
                break;
            }
            let tick = server.driver().tick();
            if mode == HostMode::Listen {
                server.push_local_input(tick, 2);
            }
            server.advance_tick(|_, inputs| sim.step(inputs));
            ran += 1;
            for (&peer, &x) in &sim.positions {
                let _ = rep.upsert(peer.0, Vec3::new(x as f32, 0.0, 0.0), 0);
            }
            packets.clear();
            rep.send_tick(NetTick(tick as u32), &sim, &mut packets)
                .map_err(err)?;
            for pkt in packets.drain(..) {
                let _ = server.send(pkt.peer, Channel::Unreliable, &tag(TAG_SNAP, &pkt.bytes));
            }
        }
        server.flush(now);
    }
    for _ in 0..20 {
        now += STEP_MS;
        server.update(now);
        for (c, interp) in clients.iter_mut().zip(&mut interps) {
            c.update(now);
            drain_client(c, interp, false);
        }
    }
    let mut seat_messages = 0;
    while server.poll_local_message().is_some() {
        seat_messages += 1;
    }
    let bot = (bots > 0)
        .then(|| clients.last().and_then(NetClient::peer_id))
        .flatten();
    let mut scratch = Vec::new();
    let mut remote_views: Vec<BTreeMap<PeerId, i32>> = interps
        .iter()
        .map(|interp| {
            interp
                .keys()
                .filter_map(|k| {
                    interp.latest(k, &mut scratch)?;
                    match scratch.first() {
                        Some(FieldValue::I32(x)) => Some((PeerId(k), *x)),
                        _ => None,
                    }
                })
                .collect()
        })
        .collect();
    let bot_view = if bots > 0 { remote_views.pop() } else { None };
    let local_host_pos =
        (mode == HostMode::Listen).then(|| sim.positions.get(&PeerId::SERVER).copied().unwrap_or(0));
    Ok(RunReport {
        mode,
        sim_steps: sim.steps,
        positions: sim.positions,
        local_host_pos,
        remote_views,
        bot_view,
        bot,
        session_peers: server.session().peers().count(),
        seat_messages,
    })
}

/// Runs listen mode by default, or dedicated mode when `dedicated` is passed.
pub fn main() -> ExitCode {
    let mode = if std::env::args().nth(1).as_deref() == Some("dedicated") {
        HostMode::Dedicated
    } else {
        HostMode::Listen
    };
    match run(mode, 2, 60) {
        Ok(r) => {
            println!(
                "net_core_listen ({:?}): steps={} positions={:?} local={:?} remotes={:?} bot={:?} peers={}",
                r.mode,
                r.sim_steps,
                r.positions,
                r.local_host_pos,
                r.remote_views,
                r.bot_view,
                r.session_peers
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("net_core_listen: {e}");
            ExitCode::FAILURE
        }
    }
}
