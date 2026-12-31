// SPDX-License-Identifier: MPL-2.0
//! ECS-free session drivers (ADR-16167): a game that runs its own simulation, and builds
//! `regia_net` with `default-features = false`, hosts and joins sessions through these plain
//! structs, driven by an explicit `poll(now_ms)`.
//!
//! [`SessionHostDriver`] owns a [`SessionServer`] core and its datagram transport (UDP, the
//! in-memory network, or the game half of a relay split); [`SessionClientDriver`] owns a
//! [`SessionClient`] core and its transport, connected to an address or joined by code through a
//! relay. Each `poll` is the same step the ECS `NetSession` runs (transport receive, core update,
//! transport send), through the same code, so the two builds are identical on the wire.
//!
//! The caller owns the clock: `now_ms` is any monotonic millisecond count (a
//! [`crate::server_host::HostClock`], a fixed-step counter in a test). Events are read from the
//! core ([`SessionServer::poll_event`]) on the host and returned by [`SessionClientDriver::poll`]
//! on the client. A client that timed out reconnects with [`SessionClientDriver::reconnect_on`]:
//! the same target (address or join code), the session's reconnect token and the transport's last
//! resume ticket, while the host's grace slot lasts. The ECS session runs that timeline by itself
//! ([`crate::reconnect::Reconnector`] paces it for a driver too).

use std::net::SocketAddr;
use std::path::PathBuf;

use super::endpoint::{
    ClientLink, ReconnectToken, Rejoin, ServerLink, check_client_secret, check_host_secret, client_config,
    client_step, code_client_config, endpoint_client, endpoint_server, hello, join_link,
    prepare_host_options, server_config, server_step,
};
pub use super::endpoint::{ConnectOptions, SessionError};
use crate::connection::LinkStats;
use crate::crypto::{ServerIdentity, ServerKey};
use crate::known_hosts::FirstUsePin;
use crate::server_host::relay_path::JoinRoute;
use crate::session::hub::LoopbackClients;
use crate::session::lifecycle::{
    ClientSessionEvent, ClientSessionState, HostOptions, LinkId, SessionClient, SessionServer,
    SessionSettings,
};
use crate::session::manifest::ContentManifest;
use crate::session::proto::DisconnectReason;
use crate::socket::DatagramSocket;

/// The unix-epoch second a driver's step clock starts at, read once: 0 on a target without a
/// system clock (`wasm32`, where `SystemTime::now` panics).
fn unix_base_now() -> u64 {
    if cfg!(target_arch = "wasm32") {
        0
    } else {
        crate::session::unix_now_s()
    }
}

/// What a [`SessionHostDriver`] hosts with beside its [`HostOptions`].
#[derive(Clone)]
pub struct HostSetup {
    /// The session settings (timeouts, encryption, rate control, grace).
    pub settings: SessionSettings,
    /// This process's content manifest, announced in `Welcome` and in version probe answers.
    pub manifest: ContentManifest,
    /// The server's persistent key pair; `None` makes a fresh key per run (clients that pin a
    /// key in a known-hosts store then refuse the next run).
    pub identity: Option<ServerIdentity>,
    /// A dedicated server (true) or a listen server, whose clients share the host's uplink and
    /// which Android caps at `android_listen_max_clients`.
    pub dedicated: bool,
    /// `replication.android_listen_max_clients` (spec 72 § 14): the player cap of an Android
    /// listen server.
    pub android_listen_max_clients: u32,
    /// The unix-epoch second at `now_ms` 0: ban and join decisions read `unix_base_s + now_ms /
    /// 1000` (ADR-4772), never the system clock mid-step. [`Self::new`] reads the system clock
    /// once.
    pub unix_base_s: u64,
}

impl HostSetup {
    /// A dedicated host with these settings and manifest, a fresh key and the system clock's
    /// current second as its unix base.
    pub fn new(settings: SessionSettings, manifest: ContentManifest) -> Self {
        Self {
            settings,
            manifest,
            identity: None,
            dedicated: true,
            android_listen_max_clients: crate::settings::ANDROID_LISTEN_MAX_CLIENTS_DEFAULT,
            unix_base_s: unix_base_now(),
        }
    }
}

/// An ECS-free session host: a [`SessionServer`] core, its datagram transport and an (empty
/// unless the caller adds some) set of loopback clients, stepped by [`Self::poll`].
pub struct SessionHostDriver {
    core: Box<SessionServer>,
    sims: LoopbackClients,
    link: Option<Box<dyn ServerLink>>,
    dedicated: bool,
    unix_base_s: u64,
}

impl std::fmt::Debug for SessionHostDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHostDriver")
            .field("session_id", &self.core.session_id())
            .field("dedicated", &self.dedicated)
            .field("networked", &self.link.is_some())
            .finish()
    }
}

impl SessionHostDriver {
    /// Hosts without a network transport: only loopback clients ([`Self::loopback_mut`]) join.
    ///
    /// # Errors
    ///
    /// `level_not_found` for a level name longer than 255 bytes.
    pub fn host_local(setup: HostSetup, opts: HostOptions) -> Result<Self, SessionError> {
        let opts = prepare_host_options(opts, setup.dedicated, setup.android_listen_max_clients)?;
        let mut core = SessionServer::new(
            setup.settings.clone(),
            opts,
            setup.manifest,
            crate::handshake::fresh_secret(),
        );
        // The capacity check clamps to this on Android even when a later `set_options` raises
        // `max_players` (spec 72 § 14).
        if cfg!(target_os = "android") && !setup.dedicated {
            core.set_android_listen_cap(Some(setup.android_listen_max_clients));
        }
        Ok(Self {
            core: Box::new(core),
            sims: LoopbackClients::new(setup.settings),
            link: None,
            dedicated: setup.dedicated,
            unix_base_s: setup.unix_base_s,
        })
    }

    /// Hosts on a datagram socket: UDP, the in-memory network, or the game half of
    /// [`crate::server_host::relay_path::relay_split`] when a relay registrar shares the port.
    ///
    /// # Errors
    ///
    /// `password_needs_encryption` when a password or admin token would cross a non-loopback
    /// link with encryption off; `level_not_found` for a level name longer than 255 bytes.
    pub fn host_on<S: DatagramSocket + Send + 'static>(
        socket: S,
        setup: HostSetup,
        opts: HostOptions,
    ) -> Result<Self, SessionError> {
        check_host_secret(&setup.settings, &opts, &socket)?;
        let config = server_config(&setup.settings, &opts, setup.dedicated, setup.identity.clone());
        let server = endpoint_server(socket, config, &setup.manifest);
        let mut host = Self::host_local(setup, opts)?;
        host.link = Some(Box::new(server));
        Ok(host)
    }

    /// One session step at `now_ms`: transport receive, the core and loopback clients' update,
    /// transport send. Read the step's events with [`SessionServer::poll_event`] on
    /// [`Self::core_mut`].
    pub fn poll(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("session_host_driver").entered();
        // Ban and join decisions read this clock (ADR-4772), not the system clock.
        self.core
            .set_unix_now_s(self.unix_base_s.saturating_add(now_ms / 1000));
        server_step(&mut self.core, &mut self.sims, self.link.as_deref_mut(), now_ms);
        // Ended loopback clients leave the step; the core's events report their ends.
        drop(self.sims.prune());
    }

    /// The session core: peers, players, bans, options, events.
    pub fn core(&self) -> &SessionServer {
        &self.core
    }

    /// The session core, to kick, ban, travel, drain or read events.
    pub fn core_mut(&mut self) -> &mut SessionServer {
        &mut self.core
    }

    /// The loopback clients the step runs beside the transport's.
    pub fn loopback(&self) -> &LoopbackClients {
        &self.sims
    }

    /// The loopback clients, to add in-process clients (tests, a listen host's own player).
    pub fn loopback_mut(&mut self) -> &mut LoopbackClients {
        &mut self.sims
    }

    /// The session id.
    pub fn session_id(&self) -> u64 {
        self.core.session_id()
    }

    /// True for a dedicated host.
    pub fn is_dedicated(&self) -> bool {
        self.dedicated
    }

    /// The transport's bound address; `None` for a local host.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.link.as_ref().and_then(|l| l.local_addr())
    }

    /// The server's public key; `None` for a local host or with encryption off.
    pub fn server_key(&self) -> Option<ServerKey> {
        self.link.as_ref().and_then(|l| l.server_key())
    }

    /// Marks a relay's IP (spec 120 § 10.6, ADR-8183): every client that relay forwards shares
    /// the IP, so the per-IP caps count them by address. False for a local host.
    pub fn add_relay_ip(&mut self, ip: std::net::IpAddr) -> bool {
        match &mut self.link {
            Some(l) => {
                l.add_relay_ip(ip);
                true
            }
            None => false,
        }
    }

    /// The transport's estimates for one link; `None` for a link it does not know.
    pub fn link_stats(&self, link: LinkId) -> Option<LinkStats> {
        self.link.as_ref().and_then(|l| l.link_stats(link))
    }

    /// The transport's connection quality for one link (ADR-8182).
    pub fn link_quality(&self, link: LinkId) -> Option<crate::quality::PeerQuality> {
        self.link.as_ref().and_then(|l| l.link_quality(link))
    }

    /// The transport endpoint's counters; `None` for a local host.
    pub fn totals(&self) -> Option<crate::status::EndpointTotals> {
        self.link.as_ref().map(|l| l.totals())
    }
}

/// What a [`SessionClientDriver`] connects with beside its [`ConnectOptions`].
#[derive(Debug, Clone)]
pub struct ClientSetup {
    /// The session settings (timeouts, encryption, rate control).
    pub settings: SessionSettings,
    /// This process's content manifest, sent in the `Hello`.
    pub manifest: ContentManifest,
    /// The known-hosts store a connect to an address pins the server's key in (ADR-3283);
    /// `None` keeps no store. A join by code takes the key the host deposited with its code.
    pub known_hosts: Option<PathBuf>,
    /// Send `LevelReady` as soon as the server names a level (on by default; a game with real
    /// level loading turns it off and calls [`SessionClient::level_loaded`]).
    pub auto_level_ready: bool,
}

impl ClientSetup {
    /// A client with these settings and manifest, no known-hosts store and `auto_level_ready`.
    pub fn new(settings: SessionSettings, manifest: ContentManifest) -> Self {
        Self {
            settings,
            manifest,
            known_hosts: None,
            auto_level_ready: true,
        }
    }
}

/// Where a client driver connected, so a reconnect goes the same way.
#[derive(Debug, Clone)]
enum Target {
    Address(SocketAddr),
    Code { relay: SocketAddr, code: String },
}

/// An ECS-free session client: a [`SessionClient`] core and its datagram transport, stepped by
/// [`Self::poll`].
pub struct SessionClientDriver {
    setup: ClientSetup,
    core: Box<SessionClient>,
    link: Box<dyn ClientLink>,
    target: Target,
    opts: ConnectOptions,
    last_token: Option<ReconnectToken>,
    last_rejoin: Option<Rejoin>,
}

impl std::fmt::Debug for SessionClientDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionClientDriver")
            .field("state", self.core.state())
            .field("target", &self.target)
            .finish()
    }
}

impl SessionClientDriver {
    /// Connects to `server` on a datagram socket.
    ///
    /// # Errors
    ///
    /// `password_needs_encryption` when a password would cross a non-loopback link with
    /// encryption off; a known-hosts store error; `transport_error` when the transport cannot
    /// start.
    pub fn connect_on<S: DatagramSocket + Send + 'static>(
        socket: S,
        server: SocketAddr,
        setup: ClientSetup,
        opts: ConnectOptions,
        now_ms: u64,
    ) -> Result<Self, SessionError> {
        Self::first(socket, setup, opts, Target::Address(server), now_ms)
    }

    /// Joins by code on a datagram socket (spec 120 § 10.7, ADR-8183): looks `code` up on
    /// `relay`, tries the host's address and, when nothing answers within
    /// `server_host::RELAY_FALLBACK_MS`, plays through a relay allocation of its own, on this
    /// one socket. A failure ends the connection with a lowercase code (`join_timeout`,
    /// `join_refused`, `join_ticket_invalid`, `relay_too_old`, `relay_full`,
    /// `relay_no_allocation`) in the `Disconnected` event.
    ///
    /// # Errors
    ///
    /// A code that is not one (`transport_error` with `join_code_invalid`), or a password with
    /// encryption off.
    pub fn connect_by_code_on<S: DatagramSocket + Send + 'static>(
        socket: S,
        relay: SocketAddr,
        code: &str,
        setup: ClientSetup,
        opts: ConnectOptions,
        now_ms: u64,
    ) -> Result<Self, SessionError> {
        let target = Target::Code {
            relay,
            code: code.to_owned(),
        };
        Self::first(socket, setup, opts, target, now_ms)
    }

    fn first<S: DatagramSocket + Send + 'static>(
        socket: S,
        setup: ClientSetup,
        opts: ConnectOptions,
        target: Target,
        now_ms: u64,
    ) -> Result<Self, SessionError> {
        let (core, link) = open(socket, &setup, &opts, &target, None, None, now_ms)?;
        Ok(Self {
            setup,
            core,
            link,
            target,
            opts,
            last_token: None,
            last_rejoin: None,
        })
    }

    /// One session step at `now_ms`: transport receive, core update, transport send. Returns the
    /// step's events.
    pub fn poll(&mut self, now_ms: u64) -> Vec<ClientSessionEvent> {
        let _span = tracing::trace_span!("session_client_driver").entered();
        let mut events = Vec::new();
        client_step(
            &mut self.core,
            Some(&mut *self.link),
            now_ms,
            self.setup.auto_level_ready,
            &mut self.last_token,
            &mut events,
        );
        events
    }

    /// Reconnects to the same target on a fresh socket with `resume`: the `Hello` carries the
    /// session's reconnect token and the transport presents the last accept's resume ticket, so a
    /// host still holding the grace slot (spec 77 § 16) gives back the same peer and players. A
    /// join by code comes back by code: the path (direct or relayed) is chosen again.
    ///
    /// # Errors
    ///
    /// As [`Self::connect_on`] / [`Self::connect_by_code_on`].
    pub fn reconnect_on<S: DatagramSocket + Send + 'static>(
        &mut self,
        socket: S,
        now_ms: u64,
    ) -> Result<(), SessionError> {
        self.last_token = self.core.reconnect_token().or(self.last_token);
        // An attempt that never connected has no ticket: the last accept's stays.
        if let Some(rejoin) = self.link.rejoin() {
            self.last_rejoin = Some(rejoin);
        }
        self.opts.resume = true;
        let (core, link) = open(
            socket,
            &self.setup,
            &self.opts,
            &self.target,
            self.last_token,
            self.last_rejoin.clone(),
            now_ms,
        )?;
        self.core = core;
        self.link = link;
        Ok(())
    }

    /// Leaves with `client_quit`; the goodbye goes out over the next polls.
    pub fn disconnect(&mut self, now_ms: u64) {
        self.core.disconnect(DisconnectReason::ClientQuit, now_ms);
    }

    /// The session core.
    pub fn core(&self) -> &SessionClient {
        &self.core
    }

    /// The session core, to send game messages, streams and `LevelReady`.
    pub fn core_mut(&mut self) -> &mut SessionClient {
        &mut self.core
    }

    /// The client's state.
    pub fn state(&self) -> &ClientSessionState {
        self.core.state()
    }

    /// The session's reconnect token: the current `Welcome`'s, else the last one seen.
    pub fn reconnect_token(&self) -> Option<[u8; crate::session::proto::RECONNECT_TOKEN_BYTES]> {
        self.core.reconnect_token().or(self.last_token)
    }

    /// The server's proven key; `None` before the transport connected or on a plain link.
    pub fn server_key(&self) -> Option<ServerKey> {
        self.link.server_key()
    }

    /// True when the link to the server is encrypted.
    pub fn is_sealed(&self) -> bool {
        self.link.is_sealed()
    }

    /// The join-by-code path (`resolving`, `direct`, `direct_chosen`, `relayed`, `failed`);
    /// `None` for a connect to an address.
    pub fn join_route(&self) -> Option<JoinRoute> {
        self.link.join_route()
    }

    /// The transport's estimates for the link to the server.
    pub fn link_stats(&self) -> Option<LinkStats> {
        self.link.link_stats()
    }

    /// The transport's connection quality of the link to the server (ADR-8182).
    pub fn link_quality(&self) -> Option<crate::quality::PeerQuality> {
        self.link.link_quality()
    }

    /// Backward steps of the client's server-tick estimate.
    pub fn clock_steps_back(&self) -> u64 {
        self.link.clock_steps_back()
    }

    /// Observed server tick progression rate relative to nominal (`1.0` nominal, `0.0` stalled).
    pub fn clock_rate(&self) -> f64 {
        self.link.clock_rate()
    }

    /// Rate-tracking state of the client's server-tick estimate at `now_ms`.
    pub fn clock_rate_state(&self, now_ms: u64) -> crate::feedback::ClockRateState {
        self.link.clock_rate_state(now_ms)
    }

    /// The transport endpoint's counters; `None` before there is an endpoint.
    pub fn totals(&self) -> Option<crate::status::EndpointTotals> {
        self.link.totals()
    }
}

/// Opens the transport to `target` on `socket` and sends the `Hello`: the same configuration and
/// checks as the ECS session's connect paths. `rejoin` is presented only on a `resume` connect.
fn open<S: DatagramSocket + Send + 'static>(
    socket: S,
    setup: &ClientSetup,
    opts: &ConnectOptions,
    target: &Target,
    last_token: Option<ReconnectToken>,
    rejoin: Option<Rejoin>,
    now_ms: u64,
) -> Result<(Box<SessionClient>, Box<dyn ClientLink>), SessionError> {
    let rejoin = if opts.resume { rejoin } else { None };
    let settings = &setup.settings;
    let link: Box<dyn ClientLink> = match target {
        Target::Address(server) => {
            check_client_secret(settings, opts, *server)?;
            // Trust on first use (ADR-3283): a key the store holds for this host becomes the
            // transport's pin, so a different key fails the handshake before any secret is sent.
            let (server_key, pin) = match (opts.server_key, setup.known_hosts.as_deref()) {
                (None, Some(path)) if !opts.allow_unpinned => {
                    let (pin, pinned) =
                        FirstUsePin::start(path, &server.to_string()).map_err(SessionError::KnownHosts)?;
                    (pinned, Some(pin))
                }
                (key, _) => (key, None),
            };
            let config = client_config(settings, opts, server_key, rejoin);
            Box::new(endpoint_client(socket, *server, config, &setup.manifest, pin)?)
        }
        Target::Code { relay, code } => {
            check_client_secret(settings, opts, *relay)?;
            let config = code_client_config(settings, opts, rejoin);
            Box::new(join_link(socket, *relay, code, config)?)
        }
    };
    let mut core = SessionClient::new(settings.clone());
    core.connect(
        hello(
            setup.manifest.protocol_hash,
            setup.manifest.clone(),
            opts,
            last_token,
        ),
        now_ms,
    );
    Ok((Box::new(core), link))
}
