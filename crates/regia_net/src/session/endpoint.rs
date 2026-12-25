// SPDX-License-Identifier: MPL-2.0
//! The session over a datagram transport, without `regia_ecs`: the links that carry a
//! [`SessionServer`] or [`SessionClient`] over the `regia_net` endpoints (UDP, the in-memory
//! network, a relay's `JoinSocket`), the transport configs a session derives from its settings,
//! and the one step each side runs. `NetSession` (the ECS resource) and the ECS-free
//! [`crate::session::driver`] types both drive the session through these, so the two are one
//! implementation on the wire (ADR-16167).

use std::collections::BTreeMap;
use std::net::SocketAddr;

use crate::client::{ClientConfig, ClientEnd, ClientEvent, NetClient};
use crate::connection::{Channel, LinkStats, PeerPacing};
use crate::crypto::{ResumeCredential, ServerIdentity, ServerKey, secret_would_be_plain};
use crate::handshake::DisconnectReason as TransportReason;
use crate::handshake::RESUME_TICKET_BYTES;
use crate::known_hosts::{FirstUsePin, KnownHostsError};
use crate::model::PeerId;
use crate::payload::NetGame;
use crate::server::{NetServer, ServerConfig, ServerEvent};
use crate::server_host::join::JoinError;
use crate::server_host::relay_path::{JoinPath, JoinRoute, JoinSocket, fresh_allocation_key};
use crate::session::hub::LoopbackClients;
use crate::session::lifecycle::{
    ClientSessionEvent, ClientSessionState, HostOptions, LinkId, PeerState, SessionClient, SessionServer,
    SessionSettings,
};
use crate::session::manifest::ContentManifest;
use crate::session::proto::{DisconnectReason, Hello, RECONNECT_TOKEN_BYTES};
use crate::socket::DatagramSocket;

/// The datagram game the session endpoints speak: the same game id and version as the public
/// `SessionWire` of `net_session`, so either type reaches the other's peers.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EndpointWire;

impl NetGame for EndpointWire {
    type Message = Vec<u8>;
    type Input = ();
    type JoinData = ();
    const GAME_ID: &'static str = "regia.session";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Client-side options of a session connect (`NetSession::connect`, or
/// [`crate::session::driver::SessionClientDriver`] without `ecs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    /// One name per local player.
    pub player_names: Vec<String>,
    /// Password.
    pub password: Option<String>,
    /// Opaque authenticator data.
    pub auth: Option<Vec<u8>>,
    /// The client's downstream limit, bytes per second.
    pub client_rate_bytes: u32,
    /// Resume the last session's grace slot with its reconnect token.
    pub resume: bool,
    /// The server's public key. Without it the client trusts the key on first use through the
    /// session's known-hosts store (`NetSession::set_known_hosts`, ADR-3283), or, with no store,
    /// takes any key, which stops a listener but not an attacker in the middle (ADR-1901). An
    /// explicit key wins: the store is neither read nor written.
    pub server_key: Option<ServerKey>,
    /// Skip the known-hosts store for this connection: neither check nor record the server's key
    /// (LAN development against servers that make a new key every run). Off by default; with it
    /// and no `server_key`, an attacker in the middle can read the `Hello` and its password.
    pub allow_unpinned: bool,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            player_names: vec!["player".into()],
            password: None,
            auth: None,
            client_rate_bytes: 49_152,
            resume: false,
            server_key: None,
            allow_unpinned: false,
        }
    }
}

/// Why a session call failed (spec 77 § 11).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// A session is already running.
    #[error("a session is already running")]
    AlreadyInSession,
    /// Server-only call on a client or idle session.
    #[error("not a server")]
    NotServer,
    /// Client-only call on a server or idle session.
    #[error("not a client")]
    NotClient,
    /// No such player.
    #[error("unknown player")]
    PlayerUnknown,
    /// No such level.
    #[error("level not found")]
    LevelNotFound,
    /// A stream above 64 MiB.
    #[error("stream larger than 64 MiB")]
    StreamTooLarge,
    /// Already 4 streams in flight.
    #[error("too many streams in flight")]
    TooManyStreams,
    /// More than 256 simulated clients.
    #[error("at most 256 simulated clients")]
    SimClientsLimit,
    /// A ban entry that does not parse.
    #[error("bad ban entry: {0}")]
    BadBan(String),
    /// The ban entry was added (it applies for this run) but `bans.ron` could not be saved
    /// (a locked file, a read-only store, a full disk): the caller should still remove the
    /// peer, and the operator keeps the entry only until the next restart.
    #[error("ban list save failed: {0}")]
    BanStoreSaveFailed(String),
    /// The transport failed.
    #[error("transport: {0}")]
    Transport(String),
    /// A password or admin token would cross a non-loopback link in the clear.
    #[error("a password or admin token needs an encrypted link: `encryption` is off")]
    PasswordNeedsEncryption,
    /// The known-hosts store could not be used (damaged, newer, bad host id): the connection is
    /// refused rather than made unpinned. The code is the store's (`net_known_hosts_unreadable`,
    /// `net_known_hosts_newer`, `net_bad_host_id`).
    #[error("known hosts: {0}")]
    KnownHosts(KnownHostsError),
}

impl SessionError {
    /// The lowercase agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::AlreadyInSession => "already_in_session",
            Self::NotServer => "net_not_server",
            Self::NotClient => "net_not_client",
            Self::PlayerUnknown => "player_unknown",
            Self::LevelNotFound => "level_not_found",
            Self::StreamTooLarge => "stream_too_large",
            Self::TooManyStreams => "too_many_streams",
            Self::SimClientsLimit => "sim_clients_limit",
            Self::BadBan(_) => "ban_invalid",
            Self::BanStoreSaveFailed(_) => "ban_store_save_failed",
            Self::Transport(_) => "transport_error",
            Self::PasswordNeedsEncryption => "password_needs_encryption",
            Self::KnownHosts(e) => e.code(),
        }
    }
}

/// A session reconnect token (the `Welcome`'s).
pub(crate) type ReconnectToken = [u8; RECONNECT_TOKEN_BYTES];

pub(crate) fn truncate_text(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// Host options as a session server takes them: `Welcome` carries the level, name and message
/// of the day in length-limited fields, so a longer level is refused and longer texts are cut (at
/// a character boundary); an Android listen server serves at most `android_listen_max` players
/// (spec 72 § 14), so the reported capacity matches what the capacity check enforces.
pub(crate) fn prepare_host_options(
    mut opts: HostOptions,
    dedicated: bool,
    android_listen_max: u32,
) -> Result<HostOptions, SessionError> {
    if opts.level.len() > 255 {
        return Err(SessionError::LevelNotFound);
    }
    truncate_text(&mut opts.name, 255);
    truncate_text(&mut opts.motd, 4096);
    opts.max_players = crate::settings::listen_capacity(
        cfg!(target_os = "android"),
        dedicated,
        opts.max_players,
        android_listen_max,
    );
    Ok(opts)
}

/// A password or admin token may not cross a non-loopback link in the clear.
pub(crate) fn check_host_secret<S: DatagramSocket>(
    settings: &SessionSettings,
    opts: &HostOptions,
    socket: &S,
) -> Result<(), SessionError> {
    let has_secret = !opts.password.is_empty() || opts.admin_token.is_some();
    if has_secret
        && let Ok(bind) = socket.local_addr()
        && secret_would_be_plain(settings.encryption, bind)
    {
        return Err(SessionError::PasswordNeedsEncryption);
    }
    Ok(())
}

/// A client password may not cross a non-loopback link to `to` in the clear.
pub(crate) fn check_client_secret(
    settings: &SessionSettings,
    opts: &ConnectOptions,
    to: SocketAddr,
) -> Result<(), SessionError> {
    let has_password = opts.password.as_deref().is_some_and(|p| !p.is_empty());
    if has_password && secret_would_be_plain(settings.encryption, to) {
        return Err(SessionError::PasswordNeedsEncryption);
    }
    Ok(())
}

/// The transport config of a session server.
pub(crate) fn server_config(
    settings: &SessionSettings,
    opts: &HostOptions,
    dedicated: bool,
    identity: Option<ServerIdentity>,
) -> ServerConfig {
    ServerConfig {
        health: crate::session::HealthPolicy::default().with_timeouts(settings.timeout_policy()),
        max_peers: (opts.max_players + settings.max_handshaking) as usize,
        tick_rate_hz: opts.tick_hz,
        crypto: settings.encryption,
        identity,
        link: crate::LinkConfig {
            rate: settings.rate_control.server(),
            ..crate::LinkConfig::default()
        },
        // The transport keeps a timed-out player's ticket for the session's reconnect grace
        // (ADR-10088): its reconnect is then a one-round-trip transport resume under the same
        // link, followed by the session's own token resume. 0 keeps none, as the session's
        // grace of 0 keeps no slot.
        resume_grace_ms: (settings.reconnect_grace_s.max(0.0) * 1000.0) as u64,
        // A listen server's clients share the host's home uplink (spec 120 § 4.2 item 8).
        shared_uplink: !dedicated && settings.rate_control.listen_shared_uplink,
        uplink_bytes_per_second: settings.rate_control.uplink_bytes_per_second,
        ..ServerConfig::default()
    }
}

/// The server link of a session hosted on `socket`.
pub(crate) fn endpoint_server<S: DatagramSocket + Send + 'static>(
    socket: S,
    config: ServerConfig,
    manifest: &ContentManifest,
) -> EndpointServer<S> {
    let mut server = NetServer::new(socket, config);
    server.set_version_stamp(manifest_stamp(manifest));
    EndpointServer {
        server,
        deferred: BTreeMap::new(),
        quiet: Vec::new(),
    }
}

/// The transport config of a session client that connects to an address.
pub(crate) fn client_config(
    settings: &SessionSettings,
    opts: &ConnectOptions,
    server_key: Option<ServerKey>,
    rejoin: Option<Rejoin>,
) -> ClientConfig {
    ClientConfig {
        name: opts.player_names.first().cloned().unwrap_or_default(),
        connect_timeout_ms: (settings.connect_timeout_s * 1000.0) as u64,
        crypto: settings.encryption,
        server_key,
        resume: rejoin.as_ref().map(|r| r.ticket),
        resumption: rejoin.and_then(|r| r.credential),
        link: crate::LinkConfig {
            rate: settings.rate_control.client(),
            ..crate::LinkConfig::default()
        },
        ..ClientConfig::default()
    }
    .with_timeouts(settings.timeout_policy())
}

/// The transport config of a session client that joins by code: the endpoint starts with it once
/// the join path has the host's ticket.
pub(crate) fn code_client_config(
    settings: &SessionSettings,
    opts: &ConnectOptions,
    rejoin: Option<Rejoin>,
) -> ClientConfig {
    ClientConfig {
        name: opts.player_names.first().cloned().unwrap_or_default(),
        connect_timeout_ms: (settings.connect_timeout_s * 1000.0) as u64,
        crypto: settings.encryption,
        server_key: opts.server_key,
        resume: rejoin.as_ref().map(|r| r.ticket),
        resumption: rejoin.and_then(|r| r.credential),
        ..ClientConfig::default()
    }
}

/// The client link of a session connected to `server` on `socket`.
pub(crate) fn endpoint_client<S: DatagramSocket + Send + 'static>(
    socket: S,
    server: SocketAddr,
    config: ClientConfig,
    manifest: &ContentManifest,
    pin: Option<FirstUsePin>,
) -> Result<EndpointClient<S>, SessionError> {
    let window = config.link.max_reliable_in_flight;
    let mut client = NetClient::connect(socket, server, config, &())
        .map_err(|e| SessionError::Transport(e.to_string()))?;
    client.set_version_stamp(manifest_stamp(manifest));
    Ok(EndpointClient {
        client,
        pin,
        refused: false,
        deferred: Deferred::default(),
        window,
    })
}

/// The client link of a session that joins `code` through `relay` on `socket`.
pub(crate) fn join_link<S: DatagramSocket + Send + 'static>(
    socket: S,
    relay: SocketAddr,
    code: &str,
    config: ClientConfig,
) -> Result<JoinLink<S>, SessionError> {
    let path = JoinPath::new(socket, relay, code, fresh_allocation_key())
        .map_err(|e| SessionError::Transport(format!("{}: {e}", e.code())))?;
    Ok(JoinLink {
        path,
        config,
        client: None,
        failed: false,
        pacing: None,
    })
}

/// The `Hello` a session client sends: `protocol_hash` from the game's manifest, `manifest` as the
/// session announces it (with mods and rules), and the reconnect token on a `resume` connect.
pub(crate) fn hello(
    protocol_hash: u64,
    manifest: ContentManifest,
    opts: &ConnectOptions,
    last_token: Option<ReconnectToken>,
) -> Hello {
    Hello {
        protocol_version: crate::settings::MIN_NET_PROTOCOL_VERSION,
        protocol_hash,
        manifest,
        player_names: opts.player_names.clone(),
        password: opts.password.clone(),
        auth: opts.auth.clone(),
        client_rate_bytes: opts.client_rate_bytes,
        reconnect_token: if opts.resume { last_token } else { None },
    }
}

/// One server step after the caller set the core's unix clock: transport receive, the loopback
/// clients' step with the core update, transport send.
pub(crate) fn server_step(
    core: &mut SessionServer,
    sims: &mut LoopbackClients,
    mut link: Option<&mut (dyn ServerLink + '_)>,
    now_ms: u64,
) {
    if let Some(l) = link.as_deref_mut() {
        l.receive(now_ms, core);
    }
    let (out, closes) = sims.step(core, now_ms);
    if let Some(l) = link {
        l.flush(now_ms, core, out, closes);
    }
}

/// One client step: transport receive, core update, the core's events into `events` (the
/// `Welcome`'s reconnect token into `last_token`; with `auto_level_ready`, `LevelReady` as soon as
/// a level is named), transport send.
pub(crate) fn client_step(
    core: &mut SessionClient,
    mut link: Option<&mut (dyn ClientLink + '_)>,
    now_ms: u64,
    auto_level_ready: bool,
    last_token: &mut Option<ReconnectToken>,
    events: &mut Vec<ClientSessionEvent>,
) {
    if let Some(l) = link.as_deref_mut() {
        l.receive(now_ms, core);
    }
    core.update(now_ms);
    let mut load = None;
    while let Some(e) = core.poll_event() {
        if let ClientSessionEvent::LoadLevel { travel_id, .. } = &e {
            load = Some(*travel_id);
        }
        if let ClientSessionEvent::Welcomed(w) = &e {
            *last_token = Some(w.reconnect_token);
        }
        events.push(e);
    }
    if auto_level_ready && let Some(t) = load {
        core.level_loaded(t, now_ms);
    }
    if let Some(l) = link {
        l.flush(now_ms, core);
    }
}

pub(crate) trait ServerLink: Send {
    fn receive(&mut self, now_ms: u64, core: &mut SessionServer);
    fn flush(
        &mut self,
        now_ms: u64,
        core: &mut SessionServer,
        out: Vec<crate::session::lifecycle::Outgoing>,
        closes: Vec<LinkId>,
    );
    fn local_addr(&self) -> Option<SocketAddr>;
    fn server_key(&self) -> Option<ServerKey>;
    /// The transport's estimates for one link (`None` for a link it does not know).
    fn link_stats(&self, link: LinkId) -> Option<LinkStats>;
    /// Sets the application's send limit on one link (ADR-16453); false for a link it does not
    /// know.
    #[cfg(feature = "ecs")]
    fn set_pacing(&mut self, link: LinkId, pacing: Option<PeerPacing>) -> bool;
    /// Marks a relay's IP (see `NetServer::add_relay_ip`).
    fn add_relay_ip(&mut self, ip: std::net::IpAddr);
    /// The transport's connection quality for one link (ADR-8182).
    fn link_quality(&self, _link: LinkId) -> Option<crate::quality::PeerQuality> {
        None
    }
    /// The transport endpoint's counters.
    fn totals(&self) -> crate::status::EndpointTotals;
    /// Row counts of the endpoint's per-connection tables: the transport's, the reliable
    /// messages deferred per link and the links queued to drop quietly.
    #[cfg(feature = "ecs")]
    fn table_sizes(&self) -> (crate::server::TransportTables, usize, usize);
}

pub(crate) trait ClientLink: Send {
    fn receive(&mut self, now_ms: u64, core: &mut SessionClient);
    fn flush(&mut self, now_ms: u64, core: &mut SessionClient);
    fn server_key(&self) -> Option<ServerKey>;
    fn is_sealed(&self) -> bool;
    /// The transport's estimates for the link to the server.
    fn link_stats(&self) -> Option<LinkStats>;
    /// Sets the application's send limit on the link to the server (ADR-16453).
    #[cfg(feature = "ecs")]
    fn set_pacing(&mut self, pacing: Option<PeerPacing>);
    /// The join-by-code path, for a client that joined by code.
    fn join_route(&self) -> Option<JoinRoute> {
        None
    }

    /// What the transport's last accept gave this client to come back with; `None` before the
    /// first accept.
    fn rejoin(&self) -> Option<Rejoin> {
        None
    }

    /// The transport endpoint's counters; `None` before there is an endpoint.
    fn totals(&self) -> Option<crate::status::EndpointTotals>;

    /// The socket back, for a reconnect on the same transport (ADR-8352). Only `NetSession`
    /// reconnects on the old socket; the client driver takes a new one.
    #[cfg(feature = "ecs")]
    fn into_socket(self: Box<Self>) -> Box<dyn DatagramSocket + Send>;

    /// The transport's connection quality of the link to the server (ADR-8182).
    fn link_quality(&self) -> Option<crate::quality::PeerQuality> {
        None
    }

    /// Backward steps of the client's server-tick estimate (`NetClient::clock_steps_back`).
    fn clock_steps_back(&self) -> u64 {
        0
    }

    /// Observed server tick progression rate relative to nominal (`NetClient::clock_rate`).
    fn clock_rate(&self) -> f64 {
        1.0
    }

    /// Rate-tracking state of the client's server-tick estimate (`NetClient::clock_rate_state`).
    fn clock_rate_state(&self, _now_ms: u64) -> crate::feedback::ClockRateState {
        crate::feedback::ClockRateState::Nominal
    }

    /// Input sends whose passive capacity reading was not allowed to trim the input redundancy
    /// (`NetClient::uplink_trims_unconfirmed`).
    #[cfg(feature = "ecs")]
    fn uplink_trims_unconfirmed(&self) -> u64 {
        0
    }
}

/// What a session client's reconnect presents to the transport beside the session's reconnect
/// token (spec 120 § 10.3): the transport's resume ticket of the last accept and, on a sealed
/// link to a host that keeps tickets, its resumption credential. With the credential the
/// transport connect is a one-round-trip resume (wire 6, ADR-8858, ADR-8902, ADR-10088); with the
/// ticket alone, or when the host refuses the resume, it is the full handshake of three round
/// trips that presents the ticket.
#[derive(Clone)]
pub(crate) struct Rejoin {
    pub(crate) ticket: [u8; RESUME_TICKET_BYTES],
    pub(crate) credential: Option<ResumeCredential>,
}

/// The versions a session endpoint announces at the transport (version probe answers and stamped
/// `protocol_mismatch` denies): this build's wire version and the manifest's game version,
/// protocol version and content hash (ADR-7985).
pub(crate) fn manifest_stamp(manifest: &ContentManifest) -> crate::version_probe::VersionStamp {
    crate::version_probe::VersionStamp::new(
        crate::payload::REGIA_NET_WIRE_VERSION,
        &manifest.game_version,
        manifest.protocol_version,
        manifest.content_hash,
    )
}

pub(crate) fn map_transport(reason: TransportReason) -> DisconnectReason {
    match reason {
        TransportReason::Left => DisconnectReason::ClientQuit,
        TransportReason::Timeout => DisconnectReason::Timeout,
        TransportReason::MalformedPacket => DisconnectReason::MalformedPacket,
        TransportReason::Flood => DisconnectReason::Flood,
        TransportReason::ReliableOverflow => DisconnectReason::ReliableOverflow,
        other => DisconnectReason::TransportError(other.as_str().to_owned()),
    }
}

/// Most bytes of reliable session messages one link may hold back while its transport window is
/// full. Below it a full window is flow control (streams pause, the messages wait); past it the
/// backlog is a true overflow and the link ends (spec 120 § 10.3).
pub(crate) const DEFERRED_RELIABLE_CAP: usize = 8 * 1024 * 1024;

/// Reliable session messages a link's transport refused for now, in send order.
#[derive(Debug, Default)]
pub(crate) struct Deferred {
    queue: std::collections::VecDeque<Vec<u8>>,
    bytes: usize,
}

impl Deferred {
    fn push(&mut self, bytes: Vec<u8>) {
        self.bytes += bytes.len();
        self.queue.push_back(bytes);
    }

    fn over_cap(&self) -> bool {
        self.bytes > DEFERRED_RELIABLE_CAP
    }
}

/// What a refused send means for the session: wait and retry, or end the link.
fn send_refusal_is_flow_control(e: &crate::connection::SendError) -> bool {
    matches!(
        e,
        crate::connection::SendError::Backpressure(_) | crate::connection::SendError::RateLimited
    )
}

/// True when a link's reliable window is at least half full: the session stops adding stream
/// chunks before the transport has to refuse anything.
fn window_backed_up(in_flight: usize, window: usize) -> bool {
    in_flight.saturating_mul(2) >= window.max(1)
}

pub(crate) struct EndpointServer<S: DatagramSocket> {
    server: NetServer<EndpointWire, S>,
    /// Reliable messages waiting for room in a link's window.
    deferred: BTreeMap<LinkId, Deferred>,
    /// Old links of token takeovers, dropped without a goodbye at the next flush.
    quiet: Vec<LinkId>,
}

impl<S: DatagramSocket + Send> EndpointServer<S> {
    /// Closes a link and tells the far end why. A link whose player the session holds in grace
    /// (a suspend's goodbye, the session's own silence timeout, an overflow on a silent link)
    /// keeps its transport ticket for the grace, as a transport timeout does (ADR-10088): the
    /// player's reconnect is then a one-round-trip resume of the same link.
    fn close(&mut self, core: &SessionServer, link: LinkId, reason: TransportReason) {
        if core.grace_holds_link(link) {
            self.server.kick_held(PeerId(link.0), reason);
        } else {
            self.server.kick(PeerId(link.0), reason);
        }
    }
}

impl<S: DatagramSocket + Send> ServerLink for EndpointServer<S> {
    fn receive(&mut self, now_ms: u64, core: &mut SessionServer) {
        // Ban decisions read the core's injected clock (ADR-4772), not the system clock.
        self.server.set_unix_now_s(core.now_unix_s());
        for peer in core.peer_ids() {
            if let Some(link) = core.link_of(peer) {
                self.server
                    .set_started(PeerId(link.0), core.peer_state(peer) == Some(PeerState::InGame));
            }
        }
        self.server.receive(now_ms);
        for p in self.server.session().peers() {
            core.note_link_activity(LinkId(p.id.0), p.last_seen_ms);
            // An authenticated rebind moved the peer: bans and rows follow the new address.
            core.set_link_addr(LinkId(p.id.0), p.addr);
        }
        while let Some(e) = self.server.poll_event() {
            match e {
                ServerEvent::PeerInterrupted { peer } => core.set_interrupted(LinkId(peer.0), true),
                ServerEvent::PeerRestored { peer } => core.set_interrupted(LinkId(peer.0), false),
                // A resumed transport peer keeps its id (ADR-10088): the core sees the link come up
                // again and waits for the hello with the session's reconnect token. Nothing held
                // for the connection the id had before may reach the new one.
                ServerEvent::PeerJoined { peer, .. } | ServerEvent::PeerResumed { peer, .. } => {
                    self.deferred.remove(&LinkId(peer.0));
                    let addr = self
                        .server
                        .session()
                        .peer(peer)
                        .map_or(SocketAddr::from(([0, 0, 0, 0], 0)), |p| p.addr);
                    core.link_up(LinkId(peer.0), addr, now_ms);
                    if !self.server.peer_sealed(peer) {
                        core.mark_link_plain(LinkId(peer.0));
                    }
                }
                ServerEvent::PeerLeft { peer, reason } => {
                    core.link_down(LinkId(peer.0), map_transport(reason), now_ms)
                }
                // The transport holds the timed-out player's id and ticket for the grace
                // (ADR-10088). The session holds the player itself only when it enters grace: for
                // any other player (one still loading its first join) the transport's hold has
                // nothing to come back to and ends here, so it never outlives the session's.
                ServerEvent::PeerDormant { peer, reason } => {
                    let link = LinkId(peer.0);
                    self.deferred.remove(&link);
                    core.link_down(link, map_transport(reason), now_ms);
                    if !core.grace_holds_link(link) {
                        self.server.forget_dormant(peer);
                    }
                }
                ServerEvent::Message { peer, message, .. } => core.receive(LinkId(peer.0), &message, now_ms),
                // Scored by the transport; a fatal one is followed by `PeerLeft` (ADR-7892).
                ServerEvent::Rejected { .. } => {}
                // Read through `NetSession::peer_quality` (ADR-8182).
                ServerEvent::QualityChanged { .. } => {}
                // Read through the server's `net.status` (ADR-14597).
                ServerEvent::PasswordRefused { .. } => {}
                // The banned block's peers already left with `PeerLeft` (ADR-16173).
                ServerEvent::AbuseBanned { .. } => {}
            }
        }
        self.quiet.extend(core.take_quiet_closes());
    }

    fn flush(
        &mut self,
        now_ms: u64,
        core: &mut SessionServer,
        out: Vec<crate::session::lifecycle::Outgoing>,
        closes: Vec<LinkId>,
    ) {
        let mut failed: Vec<LinkId> = Vec::new();
        // Messages held back on earlier flushes go first, in order.
        for (link, d) in &mut self.deferred {
            while let Some(front) = d.queue.front() {
                let wire = crate::session::proto::wire_channel(Channel::GAME_RPC, front);
                match self.server.send(PeerId(link.0), wire, front) {
                    Ok(()) => {
                        d.bytes -= front.len();
                        d.queue.pop_front();
                    }
                    Err(e) if send_refusal_is_flow_control(&e) => break,
                    Err(e) => {
                        tracing::warn!(link = link.0, error = ?e, "net session: held reliable send failed; disconnecting");
                        failed.push(*link);
                        break;
                    }
                }
            }
        }
        self.deferred.retain(|_, d| !d.queue.is_empty());
        // The transport would hold a reliable message for a dormant player and deliver it after
        // its resume, ahead of the new welcome: nothing is sent to a link that is down.
        let dormant: Vec<PeerId> = self.server.dormant_peers().map(|(p, _)| p).collect();
        for o in out {
            if failed.contains(&o.link) || dormant.contains(&PeerId(o.link.0)) {
                continue;
            }
            // Order on the reliable channel: behind anything already held for this link.
            if o.channel == Channel::GAME_RPC
                && let Some(d) = self.deferred.get_mut(&o.link)
            {
                d.push(o.bytes);
                continue;
            }
            // Session control on stream 0, session streams on the bulk stream (ADR-8302).
            let wire = crate::session::proto::wire_channel(o.channel, &o.bytes);
            if let Err(e) = self.server.send(PeerId(o.link.0), wire, &o.bytes) {
                if o.channel != Channel::GAME_RPC {
                    tracing::debug!(link = o.link.0, error = ?e, "net session: send failed");
                } else if send_refusal_is_flow_control(&e) {
                    // A full window is flow control, not a broken link (spec 120 § 10.3): hold
                    // the message and retry on the next flush.
                    self.deferred.entry(o.link).or_default().push(o.bytes);
                } else {
                    // A lost reliable session message (a join record, the InGame marker, a stream
                    // chunk) would leave the peer stuck: end the connection instead.
                    tracing::warn!(link = o.link.0, error = ?e, "net session: reliable send failed; disconnecting");
                    failed.push(o.link);
                }
            }
        }
        for (link, d) in &self.deferred {
            if d.over_cap() && !failed.contains(link) {
                tracing::warn!(
                    link = link.0,
                    held = d.bytes,
                    "net session: reliable backlog past its cap; disconnecting"
                );
                failed.push(*link);
            }
        }
        for link in failed {
            self.deferred.remove(&link);
            // A backlog that grew while the link was silent enters grace (`peer_lost`).
            core.link_down(link, DisconnectReason::ReliableOverflow, now_ms);
            self.close(core, link, TransportReason::ReliableOverflow);
        }
        for link in std::mem::take(&mut self.quiet) {
            self.deferred.remove(&link);
            self.server.drop_quietly(PeerId(link.0), TransportReason::Kicked);
        }
        for link in closes {
            self.deferred.remove(&link);
            self.close(core, link, TransportReason::Kicked);
        }
        // The flow-control signal for the next tick's streams.
        let window = self.server.config().link.max_reliable_in_flight;
        for peer in core.peer_ids() {
            let Some(link) = core.link_of(peer) else {
                continue;
            };
            let in_flight = self
                .server
                .session()
                .peer(PeerId(link.0))
                .map_or(0, |p| p.link.reliable_in_flight);
            let backed_up = self.deferred.contains_key(&link) || window_backed_up(in_flight, window);
            core.set_link_backpressure(link, backed_up);
        }
        self.server.flush(now_ms);
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.server.local_addr()
    }

    fn server_key(&self) -> Option<ServerKey> {
        self.server.server_key()
    }

    fn link_stats(&self, link: LinkId) -> Option<LinkStats> {
        self.server.session().peer(PeerId(link.0)).map(|p| p.link)
    }

    #[cfg(feature = "ecs")]
    fn set_pacing(&mut self, link: LinkId, pacing: Option<PeerPacing>) -> bool {
        self.server.set_peer_pacing(PeerId(link.0), pacing).is_ok()
    }

    fn add_relay_ip(&mut self, ip: std::net::IpAddr) {
        self.server.add_relay_ip(ip);
    }

    fn link_quality(&self, link: LinkId) -> Option<crate::quality::PeerQuality> {
        self.server.peer_quality(PeerId(link.0))
    }

    fn totals(&self) -> crate::status::EndpointTotals {
        self.server.totals()
    }

    #[cfg(feature = "ecs")]
    fn table_sizes(&self) -> (crate::server::TransportTables, usize, usize) {
        (self.server.table_sizes(), self.deferred.len(), self.quiet.len())
    }
}

/// The code a client ends with when the server proved a key other than the one pinned for its
/// host in the known-hosts store (ADR-3283; the `NetLink` code of ADR-2416).
pub(crate) const HOST_KEY_CHANGED_CODE: &str = "net_host_key_changed";

pub(crate) struct EndpointClient<S: DatagramSocket> {
    client: NetClient<EndpointWire, S>,
    /// Trust on first use for this connection; `None` with no store, an explicit key or
    /// `allow_unpinned`.
    pin: Option<FirstUsePin>,
    /// The store refused the key after the transport connected, and the connection was closed.
    refused: bool,
    /// Reliable messages waiting for room in the window (spec 120 § 10.3).
    deferred: Deferred,
    /// The transport's reliable window, fragments.
    window: usize,
}

impl<S: DatagramSocket + Send> EndpointClient<S> {
    /// The transport is up and the server proved its key: check it against the store before the
    /// session sends its `Hello` (which carries the password). `Err` = refuse with this code.
    fn trust_server(&mut self) -> Result<(), &'static str> {
        let (Some(pin), Some(key)) = (self.pin.as_mut(), self.client.server_key()) else {
            // No store, or a plain link: no key to pin.
            return Ok(());
        };
        match pin.on_connected(key) {
            Ok(_) => Ok(()),
            Err(e) => {
                // Another process pinned a different key between our load and this connection, or
                // the store went bad: do not stay connected to a key the store disagrees with.
                tracing::warn!(target: "regia_net", error = %e, "net session: known hosts refused the server's key");
                Err(e.code())
            }
        }
    }
}

impl<S: DatagramSocket + Send + 'static> ClientLink for EndpointClient<S> {
    #[cfg(feature = "ecs")]
    fn into_socket(self: Box<Self>) -> Box<dyn DatagramSocket + Send> {
        Box::new(self.client.into_socket())
    }

    fn rejoin(&self) -> Option<Rejoin> {
        self.client.resume_ticket().map(|ticket| Rejoin {
            ticket,
            credential: self.client.resumption(),
        })
    }

    fn totals(&self) -> Option<crate::status::EndpointTotals> {
        Some(self.client.totals())
    }

    fn receive(&mut self, now_ms: u64, core: &mut SessionClient) {
        self.client
            .set_started(core.state() == &ClientSessionState::InGame);
        self.client.receive(now_ms);
        core.note_link_activity(self.client.last_heard_ms());
        while let Some(e) = self.client.poll_event() {
            match e {
                ClientEvent::PeerInterrupted => core.set_interrupted(true),
                ClientEvent::PeerRestored => core.set_interrupted(false),
                // The client has already raised its input lead (ADR-8077); the grade is read
                // through `NetSession::link_quality` (ADR-8182).
                ClientEvent::InputsLate { .. } | ClientEvent::QualityChanged { .. } => {}
                ClientEvent::Connected { .. } => match self.trust_server() {
                    Ok(()) => core.link_up(now_ms),
                    Err(code) => {
                        self.refused = true;
                        self.client.disconnect();
                        core.link_down(DisconnectReason::TransportError(code.to_owned()), now_ms);
                    }
                },
                ClientEvent::Message { message, .. } => core.receive(&message, now_ms),
                // The refusal's detail already named the side when the server stamped it; a
                // probe answer (or its absence) arrives after the link went down.
                ClientEvent::VersionMismatch { side, message, .. } => {
                    tracing::info!(target: "regia_net", side = side.as_str(), %message, "net session: version mismatch");
                }
                // The store already ended this connection and said why.
                ClientEvent::Ended(_) if self.refused => {}
                ClientEvent::Ended(end) => {
                    let pinned_by_store = self.pin.as_ref().is_some_and(FirstUsePin::pinned_by_store);
                    let reason = match end {
                        ClientEnd::Disconnected(r) => map_transport(r),
                        ClientEnd::ConnectTimeout => DisconnectReason::Timeout,
                        // Keep the transport's detail: it names both versions and the older side.
                        ClientEnd::Denied {
                            reason: crate::handshake::DenyReason::ProtocolMismatch,
                            detail,
                        } => DisconnectReason::ProtocolMismatch(detail),
                        // The key pinned on an earlier visit is not the one the server proved.
                        ClientEnd::ServerKeyMismatch if pinned_by_store => {
                            DisconnectReason::TransportError(HOST_KEY_CHANGED_CODE.to_owned())
                        }
                        other => DisconnectReason::TransportError(other.as_str().to_owned()),
                    };
                    core.link_down(reason, now_ms);
                }
            }
        }
    }

    fn flush(&mut self, now_ms: u64, core: &mut SessionClient) {
        let mut failed = false;
        while let Some(front) = self.deferred.queue.front() {
            let wire = crate::session::proto::wire_channel(Channel::GAME_RPC, front);
            match self.client.send(wire, front) {
                Ok(()) => {
                    self.deferred.bytes -= front.len();
                    self.deferred.queue.pop_front();
                }
                Err(e) if send_refusal_is_flow_control(&e) => break,
                Err(e) => {
                    tracing::warn!(error = ?e, "net session: held reliable send failed; disconnecting");
                    failed = true;
                    break;
                }
            }
        }
        for (channel, bytes) in core.take_outgoing() {
            if failed {
                break;
            }
            if channel == Channel::GAME_RPC && !self.deferred.queue.is_empty() {
                self.deferred.push(bytes);
                continue;
            }
            let wire = crate::session::proto::wire_channel(channel, &bytes);
            if let Err(e) = self.client.send(wire, &bytes) {
                if channel != Channel::GAME_RPC {
                    tracing::debug!(error = ?e, "net session: send failed");
                } else if send_refusal_is_flow_control(&e) {
                    self.deferred.push(bytes);
                } else {
                    tracing::warn!(error = ?e, "net session: reliable send failed; disconnecting");
                    failed = true;
                }
            }
        }
        if failed || self.deferred.over_cap() {
            self.deferred = Deferred::default();
            core.link_down(DisconnectReason::ReliableOverflow, now_ms);
            self.client.disconnect();
        }
        let in_flight = self.client.status().link.map_or(0, |l| l.reliable_in_flight);
        core.set_backpressure(!self.deferred.queue.is_empty() || window_backed_up(in_flight, self.window));
        if core.take_close() {
            self.client.disconnect();
        }
        self.client.flush(now_ms);
    }

    fn server_key(&self) -> Option<ServerKey> {
        self.client.server_key()
    }

    fn is_sealed(&self) -> bool {
        self.client.is_sealed()
    }

    fn link_stats(&self) -> Option<LinkStats> {
        self.client.status().link
    }

    #[cfg(feature = "ecs")]
    fn set_pacing(&mut self, pacing: Option<PeerPacing>) {
        self.client.set_peer_pacing(pacing);
    }

    fn link_quality(&self) -> Option<crate::quality::PeerQuality> {
        self.client.quality()
    }

    fn clock_steps_back(&self) -> u64 {
        self.client.clock_steps_back()
    }

    fn clock_rate(&self) -> f64 {
        self.client.clock_rate()
    }

    fn clock_rate_state(&self, now_ms: u64) -> crate::feedback::ClockRateState {
        self.client.clock_rate_state(now_ms)
    }

    #[cfg(feature = "ecs")]
    fn uplink_trims_unconfirmed(&self) -> u64 {
        self.client.uplink_trims_unconfirmed()
    }
}

/// A client that joins by code (spec 120 § 10.7, ADR-8183): the relay's `Lookup`, then the
/// direct attempt raced against a relay allocation ([`JoinPath`]); the endpoint starts once the
/// ticket is in, on the same socket.
pub(crate) struct JoinLink<S: DatagramSocket + Send + 'static> {
    path: JoinPath<S>,
    config: ClientConfig,
    client: Option<EndpointClient<JoinSocket<S>>>,
    failed: bool,
    /// The application's send limit (ADR-16453), applied to the client once the path connects.
    pacing: Option<PeerPacing>,
}

impl<S: DatagramSocket + Send + 'static> JoinLink<S> {
    fn fail(&mut self, code: &str, now_ms: u64, core: &mut SessionClient) {
        self.failed = true;
        if let Some(c) = &mut self.client {
            c.refused = true;
            c.client.disconnect();
        }
        core.link_down(DisconnectReason::TransportError(code.to_owned()), now_ms);
    }
}

impl<S: DatagramSocket + Send + 'static> ClientLink for JoinLink<S> {
    fn rejoin(&self) -> Option<Rejoin> {
        self.client.as_ref().and_then(|c| c.rejoin())
    }

    fn totals(&self) -> Option<crate::status::EndpointTotals> {
        self.client.as_ref().and_then(|c| c.totals())
    }

    fn receive(&mut self, now_ms: u64, core: &mut SessionClient) {
        if self.failed {
            return;
        }
        self.path.update(now_ms);
        if let Some(code) = self.path.error().map(JoinError::code) {
            return self.fail(code, now_ms, core);
        }
        if self.client.is_none()
            && let Some(ticket) = self.path.ticket().cloned()
            && let Some(socket) = self.path.take_socket()
        {
            // An explicit key wins; otherwise the key the host deposited with its join code.
            let config = ClientConfig {
                server_key: self.config.server_key.or(ticket.server_key),
                ..self.config.clone()
            };
            let window = config.link.max_reliable_in_flight;
            match NetClient::connect(socket, ticket.addr, config, &()) {
                Ok(mut client) => {
                    client.set_peer_pacing(self.pacing);
                    self.client = Some(EndpointClient {
                        client,
                        pin: None,
                        refused: false,
                        deferred: Deferred::default(),
                        window,
                    });
                }
                Err(e) => return self.fail(&format!("join_connect_failed: {e}"), now_ms, core),
            }
        }
        if let Some(c) = &mut self.client {
            c.receive(now_ms, core);
        }
    }

    fn flush(&mut self, now_ms: u64, core: &mut SessionClient) {
        match &mut self.client {
            Some(c) if !self.failed => c.flush(now_ms, core),
            _ => {
                if core.take_close() {
                    self.failed = true;
                }
            }
        }
    }

    fn server_key(&self) -> Option<ServerKey> {
        self.client.as_ref().and_then(|c| c.server_key())
    }

    fn is_sealed(&self) -> bool {
        self.client.as_ref().is_some_and(|c| c.is_sealed())
    }

    fn link_stats(&self) -> Option<LinkStats> {
        self.client.as_ref().and_then(|c| c.link_stats())
    }

    #[cfg(feature = "ecs")]
    fn set_pacing(&mut self, pacing: Option<PeerPacing>) {
        self.pacing = pacing;
        if let Some(c) = &mut self.client {
            c.set_pacing(pacing);
        }
    }

    fn clock_steps_back(&self) -> u64 {
        self.client.as_ref().map_or(0, |c| c.clock_steps_back())
    }

    fn clock_rate(&self) -> f64 {
        self.client.as_ref().map_or(1.0, |c| c.clock_rate())
    }

    fn clock_rate_state(&self, now_ms: u64) -> crate::feedback::ClockRateState {
        self.client
            .as_ref()
            .map_or(crate::feedback::ClockRateState::Nominal, |c| {
                c.clock_rate_state(now_ms)
            })
    }

    #[cfg(feature = "ecs")]
    fn uplink_trims_unconfirmed(&self) -> u64 {
        self.client.as_ref().map_or(0, |c| c.uplink_trims_unconfirmed())
    }

    fn join_route(&self) -> Option<JoinRoute> {
        Some(self.path.route())
    }

    /// A join by code keeps no `last_connect`, so the reconnect never asks for this socket; it is
    /// the endpoint's once the path chose a route, else a closed one (ADR-8352, ADR-8487).
    #[cfg(feature = "ecs")]
    fn into_socket(self: Box<Self>) -> Box<dyn DatagramSocket + Send> {
        match self.client {
            Some(c) => Box::new(c.client.into_socket()),
            None => Box::new(ClosedSocket),
        }
    }
}

/// The socket of a join by code that never reached its host: every call fails `NotConnected`.
#[cfg(feature = "ecs")]
struct ClosedSocket;

#[cfg(feature = "ecs")]
impl DatagramSocket for ClosedSocket {
    fn send_to(&mut self, _bytes: &[u8], _dest: SocketAddr) -> std::io::Result<()> {
        Err(std::io::ErrorKind::NotConnected.into())
    }

    fn recv_from(&mut self, _buf: &mut [u8]) -> std::io::Result<Option<(usize, SocketAddr)>> {
        Err(std::io::ErrorKind::NotConnected.into())
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
}
