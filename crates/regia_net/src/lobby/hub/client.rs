// SPDX-License-Identifier: MPL-2.0
//! [`HubLobbyBackend`]: the hub client, a [`LobbyBackend`] over a [`NetClient`] pinned to the
//! hub's [`ServerKey`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use super::join::{JoinPlan, ReachKind, ReachOffer};
use super::wire::{
    BindingState, ChatScope, DirectoryPage, HubEvent, HubMessage, HubRequest, HubWire, RoomState, ServerCard,
    ServerNotice,
};
use super::{HubError, HubLobbyCard, HubPresence, InviteCard, PresenceRow};
use crate::client::{ClientConfig, ClientEnd, ClientEvent, NetClient};
use crate::connection::Channel;
use crate::crypto::{CryptoMode, PlayerIdentity, PlayerKey, ServerIdentity, ServerKey};
use crate::lobby::{
    LeaveReason, LobbyBackend, LobbyError, LobbyEvent, LobbyId, LobbyInfo, LobbyMember, LobbyQuery,
    LobbyServer, LobbySpec, MAX_KEYS, MAX_LOBBY_MEMBERS, MemberId, RequestId, check_chat, check_key,
    check_spec, check_value, keys,
};
use crate::socket::DatagramSocket;

/// Events kept for [`LobbyBackend::poll`]; older ones are dropped first.
const MAX_EVENTS: usize = 1024;
/// Invites kept; the oldest goes first.
const MAX_INVITES: usize = 64;
/// Global chat lines kept for [`HubLobbyBackend::take_global_chat`].
const MAX_GLOBAL_CHAT: usize = 256;
/// Requests queued while the link is still connecting.
const MAX_QUEUED: usize = 64;
/// Requests waiting for an answer.
const MAX_PENDING: usize = 256;
/// Reach asks (owner) and plans (both sides) kept until taken.
const MAX_REACH: usize = 256;
/// Version-2 notices kept until [`HubLobbyBackend::take_notices`].
const MAX_NOTICES: usize = 64;

/// Caps on what a [`HubLobbyBackend`] mirrors from the hub: directory cards, presence rows and
/// rooms. A hub, or anything answering on its key, that sends more than the caps cannot grow the
/// client without bound (ADR-16453).
///
/// Past a cap a new entry is refused and counted ([`HubLobbyBackend::mirror_drops`]); entries
/// already held still take updates and removals, so a removal makes room for a later new entry,
/// and a snapshot (`reset`) starts the count again. The defaults are above what a sanitized hub
/// sends: a hub lists at most 65 536 lobbies, and a client is in one lobby (a dedicated server in
/// one per assigned lobby, 256 being the default hub lobby cap).
///
/// `non_exhaustive`: start from [`HubClientLimits::default`] and set fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HubClientLimits {
    /// Most directory cards kept ([`HubLobbyBackend::directory`]). Default 65 536.
    pub max_directory: usize,
    /// Most presence rows kept ([`HubLobbyBackend::players`]). Default 65 536.
    pub max_players: usize,
    /// Most lobbies the client holds as a member or an assigned server. Default 256.
    pub max_rooms: usize,
}

impl Default for HubClientLimits {
    fn default() -> Self {
        Self {
            max_directory: 1 << 16,
            max_players: 1 << 16,
            max_rooms: 256,
        }
    }
}

/// Entries a [`HubLobbyBackend`] refused at its [`HubClientLimits`] since it connected.
///
/// `non_exhaustive`: a struct pattern in another crate needs `..`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HubMirrorDrops {
    /// Directory cards refused at [`HubClientLimits::max_directory`].
    pub directory: u64,
    /// Presence rows refused at [`HubClientLimits::max_players`].
    pub players: u64,
    /// Room snapshots and server assignments refused at [`HubClientLimits::max_rooms`].
    pub rooms: u64,
}

/// A member's ask for a path, as the owner sees it ([`HubLobbyBackend::reach_asks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachAsk {
    /// The lobby.
    pub lobby: LobbyId,
    /// Who asks.
    pub member: MemberId,
    /// Their handle.
    pub handle: String,
    /// Their player key, as their hub transport proved it.
    pub identity: PlayerKey,
    /// Their game socket's candidates and NAT behavior.
    pub offer: ReachOffer,
}

/// What this session publishes when it registers as a dedicated server.
///
/// `grace` of `None` is [`super::GRACE_MS_DEFAULT`] (600_000 ms). `Some(0)` stays 0: no deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRegister {
    /// Seats the server will take.
    pub capacity: u16,
    /// Seats in use.
    pub load: u16,
    /// The server's game protocol number.
    pub protocol: u32,
    /// The server's game version text.
    pub game_version: String,
    /// When set, the server offers only the relay. The planner still ignores it.
    pub relay_only: bool,
    /// Grace after the owner leaves. `None` is the default; `Some(0)` is no deadline.
    pub grace: Option<u32>,
    /// Player keys this server refuses. The hub enforces this list on approve.
    pub bans: Vec<PlayerKey>,
    /// Owner binding proofs. Empty is an ownerless server.
    pub owner_proofs: Vec<Vec<u8>>,
}

impl Default for ServerRegister {
    fn default() -> Self {
        Self {
            capacity: 1,
            load: 0,
            protocol: 1,
            game_version: String::new(),
            relay_only: false,
            grace: None,
            bans: Vec::new(),
            owner_proofs: Vec::new(),
        }
    }
}

/// A binding proof this player built with [`HubLobbyBackend::bind_server`].
///
/// `lobby.hub_bindings` is this list, not a hub-wide dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBinding {
    /// The dedicated server.
    pub server_key: ServerKey,
    /// The owner's revocation id.
    pub serial: u64,
    /// Expiry on the hub clock, milliseconds. `0` means no expiry.
    pub expiry_ms: u64,
    /// The Noise proof bytes to hand to the server.
    pub proof: Vec<u8>,
}

/// A version-2 or version-3 notice. None of these carry an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubNotice {
    /// The hub operator's notice changed (hub wire 3, ADR-16453): the new text, or `None` when
    /// the operator cleared it. Only a change is reported; [`HubLobbyBackend::notice`] holds the
    /// text in force.
    Operator(Option<String>),
    /// A bound server came online.
    ServerOnline(ServerNotice),
    /// A bound server went offline.
    ServerOffline(ServerNotice),
    /// A delegated lobby named this server session.
    LobbyAssigned {
        /// The lobby.
        lobby: LobbyId,
        /// The player key that owns it.
        owner: PlayerKey,
    },
    /// The owner's session is gone and the lobby is in grace.
    GraceStarted {
        /// The lobby.
        lobby: LobbyId,
        /// Absolute deadline, or 0 for no deadline.
        deadline_ms: u64,
    },
    /// Grace ended and the lobby closed.
    GraceEnded {
        /// The lobby.
        lobby: LobbyId,
    },
    /// One of this session's bindings changed.
    BindingChanged {
        /// The dedicated server.
        server_key: ServerKey,
        /// The revocation id.
        serial: u64,
        /// Live, expired, or revoked.
        state: BindingState,
    },
    /// The session address was confirmed or withdrawn. The address itself is not here.
    SessionConfirmed {
        /// The lobby.
        lobby: LobbyId,
        /// Whether a session address is confirmed.
        confirmed: bool,
    },
}

/// The clock a [`HubLobbyBackend`] pumps on.
#[derive(Debug, Clone)]
pub enum HubClock {
    /// Milliseconds since the clock was made (the runtime default where std has a monotonic
    /// clock).
    Monotonic(Instant),
    /// A shared value the owner sets (tests, replays, a host-driven frame clock, and the default
    /// on wasm32).
    Manual(Arc<AtomicU64>),
}

/// Whether std has a monotonic clock on this target. On `wasm32-unknown-unknown`,
/// `Instant::now` panics (there is no clock without the browser), so the hub client must not
/// read it there (ADR-8891).
const STD_HAS_MONOTONIC_CLOCK: bool = !cfg!(target_arch = "wasm32");

impl Default for HubClock {
    /// [`HubClock::Monotonic`] where std has a monotonic clock. On wasm32 a manual clock at 0:
    /// the host advances it with [`HubClock::set_ms`] (from the browser's frame clock), because
    /// std's `Instant::now` panics there.
    fn default() -> Self {
        Self::for_target(STD_HAS_MONOTONIC_CLOCK)
    }
}

impl HubClock {
    /// The default clock for a target with (`true`) or without std's monotonic clock. Without
    /// one, `Instant::now` is never called.
    fn for_target(std_has_monotonic_clock: bool) -> Self {
        if std_has_monotonic_clock {
            Self::Monotonic(Instant::now())
        } else {
            Self::manual(0)
        }
    }

    /// A manual clock at `ms`.
    pub fn manual(ms: u64) -> Self {
        Self::Manual(Arc::new(AtomicU64::new(ms)))
    }

    /// Sets a manual clock (no-op on a monotonic one).
    pub fn set_ms(&self, ms: u64) {
        if let Self::Manual(v) = self {
            v.store(ms, Ordering::Relaxed);
        }
    }

    /// Now, in milliseconds.
    pub fn now_ms(&self) -> u64 {
        match self {
            Self::Monotonic(start) => u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            Self::Manual(v) => v.load(Ordering::Relaxed),
        }
    }
}

/// How a [`HubLobbyBackend`] connects.
#[derive(Debug, Clone, Default)]
pub struct HubClientConfig {
    /// The handle this session takes on the hub.
    pub handle: String,
    /// The hub's public key. Required: [`HubLobbyBackend::connect`] refuses `None` with
    /// [`HubError::KeyUnpinned`], and a hub answering under another key ends the link with
    /// `hub_key_mismatch`.
    pub server_key: Option<ServerKey>,
    /// The clock [`LobbyBackend::poll`] pumps on.
    pub clock: HubClock,
    /// Heartbeat period in milliseconds; `None` sends one every third of the hub's idle timeout.
    pub heartbeat_ms: Option<u64>,
    /// Endpoint tuning (timeouts, conditioner). Its name, crypto mode and key are the hub's.
    pub link: ClientConfig,
    /// The player's long-term key pair: the session's identity on the hub. `None` makes a fresh
    /// one for this connection (an anonymous player; a reconnect is then a new player).
    pub identity: Option<PlayerIdentity>,
    /// As a lobby owner, approve every member's ask for a path at once (otherwise
    /// [`HubLobbyBackend::approve`]).
    pub auto_approve: bool,
    /// Ask for presence rows (`WatchPresence`) once the session is up: a hub whose
    /// [`super::HubSettings::presence`] is `on_request` sends them only then
    /// (ADR-11065). Off by default; [`HubLobbyBackend::watch_presence`] changes it later. Leave it
    /// off against a hub older than v0.8.1, which does not know the request.
    pub watch_presence: bool,
    /// Caps on the mirrored directory, presence rows and rooms (ADR-16453).
    pub limits: HubClientLimits,
}

/// The link to the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubLinkState {
    /// The handshake or the hello is in flight.
    Connecting,
    /// The hub allocated our session.
    Connected,
    /// The link ended; the code says why (`hub_key_mismatch`, or the transport's code such as
    /// `connect_timeout`, or a hub refusal of the hello such as `hub_handle_taken`).
    Ended(String),
}

enum Pending {
    Create,
    Join,
    List(LobbyQuery),
}

struct Inner<S: DatagramSocket> {
    client: NetClient<HubWire, S>,
    identity: PlayerIdentity,
    server_key: ServerKey,
    auto_approve: bool,
    asks: VecDeque<ReachAsk>,
    plans: VecDeque<JoinPlan>,
    clock: HubClock,
    link: HubLinkState,
    handle: String,
    member: Option<MemberId>,
    heartbeat_ms: Option<u64>,
    idle_ms: u64,
    last_sent_ms: u64,
    next_request: u64,
    pending: BTreeMap<u64, Pending>,
    queued: Vec<HubRequest>,
    rooms: BTreeMap<LobbyId, LobbyInfo>,
    directory: BTreeMap<LobbyId, HubLobbyCard>,
    players: BTreeMap<MemberId, PresenceRow>,
    dir_gen: u64,
    presence_gen: u64,
    invites: VecDeque<InviteCard>,
    global_chat: VecDeque<(MemberId, String, String)>,
    events: VecDeque<LobbyEvent>,
    last_error: Option<String>,
    /// Codec generation the hub speaks. `1` until [`HubLobbyBackend::note_hub_game_version`]
    /// sees game version `"2"`.
    hub_wire: u32,
    /// Whether this session has sent `AnnounceWire` for generation 2 (and the generation-3 probe
    /// after it).
    announced: bool,
    /// The generation-3 announcement awaits the hub's answer: a [`HubEvent::Notice`] (accepted)
    /// or one `hub_needs_wire_v2` refusal (a hub that knows generation 2 only), which is not an
    /// error.
    probing_v3: bool,
    /// The operator notice the hub last sent (wire 3).
    operator_notice: Option<String>,
    /// Lobbies this session hosts as the dedicated server (`LobbyAssigned`).
    assigned: BTreeSet<LobbyId>,
    /// Dedicated servers from the directory. Empty on a wire-1 mirror.
    servers: Vec<ServerCard>,
    /// Binding proofs this player built.
    bindings: Vec<LocalBinding>,
    /// Version-2 notices not yet taken.
    notices: VecDeque<HubNotice>,
    watch_presence: bool,
    limits: HubClientLimits,
    drops: HubMirrorDrops,
}

/// A [`LobbyBackend`] served by a self-hosted hub ([`super::HubHost`]): lobbies, a directory with
/// presence, and invites, with no platform account. Talks to the hub over a [`NetClient`] sealed and
/// pinned to the hub's key; [`LobbyBackend::poll`] pumps the link on the configured clock.
///
/// Beyond the trait: [`HubLobbyBackend::invite`] and [`HubLobbyBackend::invites`] (cards carry a
/// lobby id and a token, never an address; [`LobbyBackend::join`] presents a held token itself),
/// presence and friends, global chat, and the mirrored directory.
pub struct HubLobbyBackend<S: DatagramSocket> {
    inner: Mutex<Inner<S>>,
}

impl<S: DatagramSocket> std::fmt::Debug for HubLobbyBackend<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("HubLobbyBackend")
            .field("link", &inner.link)
            .field("member", &inner.member)
            .field("rooms", &inner.rooms.len())
            .finish_non_exhaustive()
    }
}

impl<S: DatagramSocket> HubLobbyBackend<S> {
    /// Starts connecting to the hub at `hub` over `socket`. Refuses an unpinned key
    /// ([`HubError::KeyUnpinned`]) and an invalid handle before any datagram is sent.
    pub fn connect(socket: S, hub: SocketAddr, config: HubClientConfig) -> Result<Self, HubError> {
        let key = config.server_key.ok_or(HubError::KeyUnpinned)?;
        let handle = super::clean_handle(&config.handle, super::HANDLE_LIMIT_BYTES)?;
        let link = ClientConfig {
            name: handle.clone(),
            crypto: CryptoMode::Required,
            server_key: Some(key),
            ..config.link
        };
        let identity = match config.identity {
            Some(i) => i,
            None => PlayerIdentity::generate().map_err(|_| HubError::Disconnected)?,
        };
        let client = NetClient::connect(socket, hub, link, &()).map_err(|_| HubError::HandleInvalid)?;
        Ok(Self {
            inner: Mutex::new(Inner {
                client,
                identity,
                server_key: key,
                auto_approve: config.auto_approve,
                asks: VecDeque::new(),
                plans: VecDeque::new(),
                clock: config.clock,
                link: HubLinkState::Connecting,
                handle,
                member: None,
                heartbeat_ms: config.heartbeat_ms,
                idle_ms: super::HubSettings::default().idle_ms,
                last_sent_ms: 0,
                next_request: 0,
                pending: BTreeMap::new(),
                queued: Vec::new(),
                rooms: BTreeMap::new(),
                directory: BTreeMap::new(),
                players: BTreeMap::new(),
                dir_gen: 0,
                presence_gen: 0,
                invites: VecDeque::new(),
                global_chat: VecDeque::new(),
                events: VecDeque::new(),
                last_error: None,
                hub_wire: super::wire::HUB_WIRE_VERSION_V1,
                announced: false,
                probing_v3: false,
                operator_notice: None,
                assigned: BTreeSet::new(),
                servers: Vec::new(),
                bindings: Vec::new(),
                notices: VecDeque::new(),
                watch_presence: config.watch_presence,
                limits: config.limits,
                drops: HubMirrorDrops::default(),
            }),
        })
    }

    /// Records the hub's game version from a version probe.
    ///
    /// `"2"` is a v0.7.2 hub: version-2 calls may be sent, and the first one (or this call, once
    /// the session is up) is preceded by `AnnounceWire`. Any other text, including empty and
    /// `"2.0"`, keeps wire 1. A version-2 call then fails with `hub_needs_wire_v2` and nothing
    /// is sent (ADR-10378).
    pub fn note_hub_game_version(&self, game_version: &str) {
        self.lock().note_hub_game_version(game_version);
    }

    /// Ends the session now: the hub is told (a goodbye, so it drops the session, its presence row
    /// and its lobby seat at once instead of after its idle timeout) and the link ends with
    /// `hub_closed` (ADR-11065). Dropping the backend does the same.
    pub fn close(self) {
        drop(self);
    }

    /// As [`HubLobbyBackend::close`], for a backend that is shared: the link ends with
    /// `hub_closed`, held lobbies report [`LobbyEvent::Left`] and later calls fail with
    /// [`LobbyError::Unavailable`]. A no-op once the link ended.
    pub fn goodbye(&self) {
        self.lock().goodbye();
    }

    /// Asks for presence rows (`true`) or stops them (`false`) on a hub whose
    /// [`super::HubSettings::presence`] is `on_request` (ADR-11065). The hub answers with
    /// a fresh directory snapshot. Do not call it against a hub older than v0.8.1.
    pub fn watch_presence(&self, watch: bool) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.watch_presence = watch;
        if inner.member.is_some() {
            inner.send(HubRequest::WatchPresence(watch))
        } else {
            // Sent with the Welcome.
            inner.connected()
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<S>> {
        // A panic while holding the lock leaves plain data behind; keep serving it.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Receives and applies hub events, heartbeats, and sends. [`LobbyBackend::poll`] calls it on
    /// the configured clock; call it yourself to drive the link at another time.
    pub fn pump(&self, now_ms: u64) {
        self.lock().pump(now_ms);
    }

    /// The link state.
    pub fn link_state(&self) -> HubLinkState {
        self.lock().link.clone()
    }

    /// Whether the link is sealed (always, once connected: the hub requires encryption).
    pub fn is_sealed(&self) -> bool {
        self.lock().client.is_sealed()
    }

    /// The last error code the hub sent (`hub_*` or a lobby code).
    pub fn last_error(&self) -> Option<String> {
        self.lock().last_error.clone()
    }

    /// Invites `handle` to `lobby` (owner only); the hub sends the invitee a card.
    pub fn invite(&self, lobby: LobbyId, handle: &str) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.owned(lobby)?;
        let handle = super::clean_handle(handle, super::HANDLE_LIMIT_BYTES).map_err(|e| e.to_lobby())?;
        inner.send(HubRequest::Invite { lobby, handle })
    }

    /// The invites received and not yet used, oldest first.
    pub fn invites(&self) -> Vec<InviteCard> {
        self.lock().invites.iter().cloned().collect()
    }

    /// Sets this session's presence.
    pub fn set_presence(&self, presence: HubPresence) -> Result<(), LobbyError> {
        self.lock().send(HubRequest::SetPresence(presence))
    }

    /// Sets this session's friends by player key (who may join its friends-only lobbies). A friend's
    /// key is its [`HubLobbyBackend::identity`], shared out of band (a friend code); handles are
    /// display names and never admit anyone (ADR-8633).
    pub fn set_friends(&self, friends: &[crate::crypto::PlayerKey]) -> Result<(), LobbyError> {
        if friends.len() > super::FRIENDS_LIMIT {
            return Err(HubError::TooManyFriends.to_lobby());
        }
        self.lock().send(HubRequest::SetFriends(friends.to_vec()))
    }

    /// Mutes or unmutes a member in lobby chat (owner only).
    pub fn mute(&self, lobby: LobbyId, member: MemberId, muted: bool) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.owned(lobby)?;
        inner.send(HubRequest::Mute { lobby, member, muted })
    }

    /// Sends a line to every session on the hub.
    pub fn send_global_chat(&self, text: &str) -> Result<(), LobbyError> {
        check_chat(text)?;
        self.lock().send(HubRequest::Chat {
            scope: ChatScope::Global,
            text: text.to_owned(),
        })
    }

    /// Drains the global chat lines received: (sender, handle, text).
    pub fn take_global_chat(&self) -> Vec<(MemberId, String, String)> {
        self.lock().global_chat.drain(..).collect()
    }

    /// This session's player key (its identity on the hub).
    pub fn identity(&self) -> PlayerKey {
        self.lock().identity.public()
    }

    /// As the owner of `lobby`, or as the dedicated server the hub assigned to it, offers how the
    /// game session's socket is reached (join brokering, [`super::join`]): its candidates (a port
    /// mapping as a `mapped` candidate), its NAT behavior when known, the relay, its join code and
    /// the join ticket.
    ///
    /// On a delegated lobby the server session is the caller. The owning player's offer is refused
    /// by the hub with `hub_not_session`.
    pub fn offer_reach(&self, lobby: LobbyId, offer: ReachOffer) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.may_host(lobby)?;
        inner.send(HubRequest::Offer { lobby, offer })
    }

    /// As a member of `lobby`, asks for a path to the owner's game session with this side's game
    /// socket candidates and NAT behavior. The plan arrives in [`HubLobbyBackend::take_plans`] once
    /// the maintainers approved.
    pub fn ask_reach(&self, lobby: LobbyId, offer: ReachOffer) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.member_of(lobby)?;
        inner.send(HubRequest::AskReach { lobby, offer })
    }

    /// As the owner, or as the dedicated server assigned to `lobby`, approves or denies a member's
    /// ask.
    ///
    /// Password, `bans.ron` and `JoinTicketCheck` stay the game server's job before it sends this.
    /// The hub forces a denial when the published ban list names the member or `load >= capacity`.
    pub fn approve(&self, lobby: LobbyId, member: MemberId, approve: bool) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.may_host(lobby)?;
        inner.asks.retain(|a| !(a.lobby == lobby && a.member == member));
        inner.send(HubRequest::Approve {
            lobby,
            member,
            approve,
        })
    }

    /// Builds an owner binding proof for `server` and keeps it on this session (`lobby.hub_bindings`).
    ///
    /// The proof is not sent. Hand the bytes to the dedicated server, which puts them on
    /// `RegisterServer`.
    ///
    /// # Errors
    ///
    /// [`LobbyError::Platform`] when the proof cannot be built.
    pub fn bind_server(
        &self,
        server: &ServerKey,
        expiry_ms: u64,
        serial: u64,
    ) -> Result<Vec<u8>, LobbyError> {
        let mut inner = self.lock();
        let claims = super::BindingClaims {
            version: 1,
            server_key: *server,
            expiry_ms,
            serial,
        };
        let payload = super::encode_binding_payload(&claims)
            .map_err(|_| LobbyError::Platform("hub_binding_invalid".into()))?;
        let proof = crate::crypto::binding::prove_binding(&inner.identity, &inner.server_key, &payload)
            .map_err(|_| LobbyError::Platform("hub_binding_invalid".into()))?;
        inner
            .bindings
            .retain(|b| !(b.server_key == *server && b.serial == serial));
        inner.bindings.push(LocalBinding {
            server_key: *server,
            serial,
            expiry_ms,
            proof: proof.clone(),
        });
        Ok(proof)
    }

    /// Binding proofs this session has built.
    pub fn bindings(&self) -> Vec<LocalBinding> {
        self.lock().bindings.clone()
    }

    /// Registers this session as the dedicated server `server`.
    ///
    /// The presence proof binds `server` to this link's handshake hash. `register.grace` of `None`
    /// is 600_000 ms; `Some(0)` stays 0.
    ///
    /// # Errors
    ///
    /// [`LobbyError::Unavailable`] before the link is sealed, [`LobbyError::Platform`] when the
    /// presence proof cannot be built, or [`HubError::NeedsWireV2`] against a version-1 hub.
    pub fn register_server(
        &self,
        server: &ServerIdentity,
        register: &ServerRegister,
    ) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        let hash = inner.client.handshake_hash().ok_or(LobbyError::Unavailable)?;
        let server_proof = crate::crypto::binding::prove_server_presence(server, &inner.server_key, &hash)
            .map_err(|_| LobbyError::Platform("hub_binding_invalid".into()))?;
        let grace_ms = register.grace.unwrap_or(super::GRACE_MS_DEFAULT);
        inner.send(HubRequest::RegisterServer {
            presence: super::ServerPresence {
                server_proof,
                proofs: register.owner_proofs.clone(),
                capacity: register.capacity,
                load: register.load,
                protocol: register.protocol,
                game_version: register.game_version.clone(),
                relay_only: register.relay_only,
                grace_ms,
                bans: register.bans.clone(),
            },
        })
    }

    /// Creates a delegated lobby on `server_key`. The answer is [`LobbyEvent::Created`].
    ///
    /// # Errors
    ///
    /// [`LobbyError::AlreadyInLobby`] when this session is already in a lobby, a spec error, or
    /// [`HubError::NeedsWireV2`] against a version-1 hub.
    pub fn create_delegated(&self, spec: &LobbySpec, server_key: ServerKey) -> Result<RequestId, LobbyError> {
        check_spec(spec)?;
        let mut inner = self.lock();
        if !inner.rooms.is_empty() {
            return Err(LobbyError::AlreadyInLobby);
        }
        inner.request(Pending::Create, |request| HubRequest::CreateDelegated {
            request,
            visibility: spec.visibility,
            max_members: spec.max_members,
            joinable: spec.joinable,
            data: spec.data.clone(),
            server_key,
        })
    }

    /// Revokes the binding `(this player, server_key, serial)`.
    ///
    /// # Errors
    ///
    /// [`HubError::NeedsWireV2`] against a version-1 hub.
    pub fn revoke_binding(&self, server_key: ServerKey, serial: u64) -> Result<(), LobbyError> {
        self.lock().send(HubRequest::RevokeBinding { server_key, serial })
    }

    /// Closes a delegated or ownerless lobby. A listen lobby stays on [`LobbyBackend::leave`].
    ///
    /// # Errors
    ///
    /// [`LobbyError::NotInLobby`] when this session neither holds nor hosts `lobby`, or
    /// [`HubError::NeedsWireV2`] against a version-1 hub.
    pub fn close_lobby(&self, lobby: LobbyId) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        if !inner.rooms.contains_key(&lobby) && !inner.assigned.contains(&lobby) {
            return Err(LobbyError::NotInLobby);
        }
        inner.send(HubRequest::CloseLobby { lobby })
    }

    /// Drains version-2 and version-3 notices (server online, grace, binding, operator). None
    /// carry an address.
    pub fn take_notices(&self) -> Vec<HubNotice> {
        self.lock().notices.drain(..).collect()
    }

    /// The hub operator's notice in force (ADR-16453), or `None`. Only a hub that speaks wire 3
    /// sends one, after this client learned the hub's game version
    /// ([`HubLobbyBackend::note_hub_game_version`]); against an older hub it stays `None`.
    pub fn notice(&self) -> Option<String> {
        self.lock().operator_notice.clone()
    }

    /// Dedicated servers the directory listed. `lobby.hub_servers` on the client mirror.
    pub fn servers(&self) -> Vec<ServerCard> {
        self.lock().servers.clone()
    }

    /// The asks waiting for this owner's approval, oldest first.
    pub fn reach_asks(&self) -> Vec<ReachAsk> {
        self.lock().asks.iter().cloned().collect()
    }

    /// Drains the plans the hub sent (as a member: how to reach the owner; as the owner: who is
    /// coming, with their candidates).
    pub fn take_plans(&self) -> Vec<JoinPlan> {
        self.lock().plans.drain(..).collect()
    }

    /// As a member, reports the path that carried the sealed handshake to the owner's session;
    /// also emits [`LobbyEvent::Reached`] locally.
    pub fn report_reach(
        &self,
        lobby: LobbyId,
        path: ReachKind,
        punch_attempts: u32,
    ) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.member_of(lobby)?;
        if let Some(member) = inner.member {
            inner.event(LobbyEvent::Reached { lobby, member, path });
        }
        inner.send(HubRequest::ReachDone {
            lobby,
            path,
            punch_attempts,
        })
    }

    /// The mirrored presence rows, in member order.
    pub fn players(&self) -> Vec<PresenceRow> {
        self.lock().players.values().cloned().collect()
    }

    /// The mirrored directory cards, in id order.
    pub fn directory(&self) -> Vec<HubLobbyCard> {
        self.lock().directory.values().cloned().collect()
    }

    /// The directory and presence generations the mirror is at.
    pub fn generations(&self) -> (u64, u64) {
        let inner = self.lock();
        (inner.dir_gen, inner.presence_gen)
    }

    /// Directory cards held, at most [`HubClientLimits::max_directory`].
    pub fn directory_len(&self) -> usize {
        self.lock().directory.len()
    }

    /// Presence rows held, at most [`HubClientLimits::max_players`].
    pub fn players_len(&self) -> usize {
        self.lock().players.len()
    }

    /// Lobbies held as a member or an assigned server, at most [`HubClientLimits::max_rooms`].
    pub fn rooms_len(&self) -> usize {
        self.lock().rooms.len()
    }

    /// Entries refused at the [`HubClientLimits`] since the backend connected.
    pub fn mirror_drops(&self) -> HubMirrorDrops {
        self.lock().drops
    }
}

impl<S: DatagramSocket> Inner<S> {
    fn event(&mut self, e: LobbyEvent) {
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(e);
    }

    fn connected(&self) -> Result<(), LobbyError> {
        match self.link {
            HubLinkState::Ended(_) => Err(LobbyError::Unavailable),
            _ => Ok(()),
        }
    }

    fn send(&mut self, rq: HubRequest) -> Result<(), LobbyError> {
        self.connected()?;
        if self.member.is_none() {
            if self.queued.len() >= MAX_QUEUED {
                return Err(LobbyError::Platform("hub_busy".into()));
            }
            self.queued.push(rq);
            return Ok(());
        }
        self.transmit(rq)
    }

    fn note_hub_game_version(&mut self, game_version: &str) {
        self.hub_wire = super::wire::hub_wire_from_game_version(game_version);
        if self.hub_wire < super::wire::HUB_WIRE_VERSION
            || self.announced
            || !matches!(self.link, HubLinkState::Connected)
        {
            return;
        }
        let _ = self.announce_wire();
    }

    /// Announces generation 2, then generation 3 (ADR-16453). A hub that knows only generation 2
    /// refuses the second with `hub_needs_wire_v2` and keeps the link on 2, so the pair works
    /// against both; `probing_v3` lets that one refusal pass without an error.
    fn announce_wire(&mut self) -> Result<(), LobbyError> {
        self.transmit(HubRequest::AnnounceWire {
            version: super::wire::HUB_WIRE_VERSION as u8,
        })?;
        self.announced = true;
        if self
            .transmit(HubRequest::AnnounceWire {
                version: super::wire::HUB_WIRE_VERSION_V3 as u8,
            })
            .is_ok()
        {
            self.probing_v3 = true;
        }
        Ok(())
    }

    fn transmit(&mut self, rq: HubRequest) -> Result<(), LobbyError> {
        let v2 = super::wire::request_is_v2_only(&rq);
        let announce = matches!(rq, HubRequest::AnnounceWire { .. });
        if (v2 || announce) && self.hub_wire < super::wire::HUB_WIRE_VERSION {
            // A version-1 hub: say so and send nothing (ADR-10378).
            self.last_error = Some(HubError::NeedsWireV2.code().to_owned());
            return Err(HubError::NeedsWireV2.to_lobby());
        }
        if v2 && !self.announced {
            self.announce_wire()?;
        }
        self.last_sent_ms = self.clock.now_ms();
        self.client
            .send(Channel::GAME_RPC, &HubMessage::Request(rq))
            .map_err(|e| LobbyError::Platform(format!("hub_send_failed: {e}")))
    }

    fn request(
        &mut self,
        pending: Pending,
        make: impl FnOnce(u64) -> HubRequest,
    ) -> Result<RequestId, LobbyError> {
        self.connected()?;
        if self.pending.len() >= MAX_PENDING {
            return Err(LobbyError::Platform("hub_busy".into()));
        }
        self.next_request += 1;
        let id = self.next_request;
        self.send(make(id))?;
        self.pending.insert(id, pending);
        Ok(RequestId(id))
    }

    fn member_of(&self, lobby: LobbyId) -> Result<&LobbyInfo, LobbyError> {
        self.rooms.get(&lobby).ok_or(LobbyError::NotInLobby)
    }

    fn owned(&self, lobby: LobbyId) -> Result<(), LobbyError> {
        let room = self.member_of(lobby)?;
        if Some(room.owner) != self.member {
            return Err(LobbyError::NotOwner);
        }
        Ok(())
    }

    /// The listen owner, or the dedicated server this hub assigned to `lobby`.
    fn may_host(&self, lobby: LobbyId) -> Result<(), LobbyError> {
        if self.assigned.contains(&lobby) {
            return Ok(());
        }
        self.owned(lobby)
    }

    fn push_notice(&mut self, notice: HubNotice) {
        if self.notices.len() >= MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(notice);
    }

    /// A lobby the hub assigned to this server, before any room snapshot. The owner id stays
    /// empty so a player-owner check still fails; the ask and the plan are not dropped.
    fn note_assigned(&mut self, lobby: LobbyId) {
        if self.rooms.contains_key(&lobby) {
            self.assigned.insert(lobby);
            return;
        }
        if self.rooms.len() >= self.limits.max_rooms {
            self.drops.rooms += 1;
            return;
        }
        self.assigned.insert(lobby);
        self.rooms.insert(
            lobby,
            LobbyInfo {
                id: lobby,
                owner: MemberId(0),
                visibility: crate::lobby::LobbyVisibility::Public,
                max_members: 0,
                joinable: true,
                members: Vec::new(),
                member_count: 0,
                data: BTreeMap::new(),
                server: None,
            },
        );
    }

    fn pump(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("lobby_hub_client_pump").entered();
        self.client.receive(now_ms);
        while let Some(e) = self.client.poll_event() {
            match e {
                ClientEvent::Connected { .. } => {
                    // The proof binds the player key to this sealed link's handshake hash.
                    let proof = self
                        .client
                        .handshake_hash()
                        .and_then(|hash| self.identity.prove(&self.server_key, &hash).ok());
                    let Some(proof) = proof else {
                        self.client.disconnect();
                        self.end(HubError::IdentityMismatch.code().to_owned());
                        continue;
                    };
                    let hello = HubRequest::Hello {
                        handle: self.handle.clone(),
                        proof,
                    };
                    if let Err(e) = self.transmit(hello) {
                        self.last_error = Some(e.to_string());
                    }
                }
                ClientEvent::Ended(end) => {
                    let code = match end {
                        ClientEnd::ServerKeyMismatch => HubError::KeyMismatch.code().to_owned(),
                        other => other.as_str().to_owned(),
                    };
                    self.end(code);
                }
                ClientEvent::Message { message, .. } => match message {
                    HubMessage::Event(ev) => self.apply(ev),
                    HubMessage::Request(_) => self.last_error = Some("hub_unexpected_request".into()),
                },
                _ => {}
            }
        }
        if self.member.is_some() {
            let period = self.heartbeat_ms.unwrap_or(self.idle_ms / 3).max(1);
            if now_ms.saturating_sub(self.last_sent_ms) >= period {
                let _ = self.transmit(HubRequest::Heartbeat);
            }
        }
        self.client.flush(now_ms);
    }

    /// The goodbye: tells the hub, flushes it out and ends the link with `hub_closed`.
    fn goodbye(&mut self) {
        if matches!(self.link, HubLinkState::Ended(_)) {
            return;
        }
        let now = self.clock.now_ms();
        self.client.disconnect();
        self.client.flush(now);
        self.end(HUB_CLOSED.to_owned());
    }

    fn end(&mut self, code: String) {
        if matches!(self.link, HubLinkState::Ended(_)) {
            return;
        }
        self.link = HubLinkState::Ended(code);
        self.member = None;
        self.queued.clear();
        let rooms: Vec<LobbyId> = self.rooms.keys().copied().collect();
        self.rooms.clear();
        for lobby in rooms {
            self.event(LobbyEvent::Left {
                lobby,
                reason: LeaveReason::Lost,
            });
        }
        let pending = std::mem::take(&mut self.pending);
        for (id, p) in pending {
            let request = RequestId(id);
            let e = match p {
                Pending::Create => LobbyEvent::Created {
                    request,
                    result: Err(LobbyError::Unavailable),
                },
                Pending::Join => LobbyEvent::Entered {
                    request,
                    result: Err(LobbyError::Unavailable),
                },
                Pending::List(_) => LobbyEvent::List {
                    request,
                    result: Err(LobbyError::Unavailable),
                },
            };
            self.event(e);
        }
    }

    fn apply(&mut self, ev: HubEvent) {
        match ev {
            HubEvent::Welcome {
                member,
                handle,
                idle_ms,
                identity,
            } => {
                // A Welcome that binds the session to another player key is not ours: whoever sent
                // it (a hub that mixed sessions up, or one that impersonates a player) is refused.
                if identity != self.identity.public() {
                    self.last_error = Some(HubError::IdentityMismatch.code().to_owned());
                    self.client.disconnect();
                    self.end(HubError::IdentityMismatch.code().to_owned());
                    return;
                }
                self.member = Some(member);
                self.handle = handle;
                self.idle_ms = idle_ms;
                self.link = HubLinkState::Connected;
                // A client that knows the hub speaks generation 2 announces at once, so the hub's
                // operator notice arrives with the session.
                if self.hub_wire >= super::wire::HUB_WIRE_VERSION
                    && !self.announced
                    && let Err(e) = self.announce_wire()
                {
                    self.last_error = Some(e.to_string());
                }
                if self.watch_presence
                    && let Err(e) = self.transmit(HubRequest::WatchPresence(true))
                {
                    self.last_error = Some(e.to_string());
                }
                for rq in std::mem::take(&mut self.queued) {
                    if let Err(e) = self.transmit(rq) {
                        self.last_error = Some(e.to_string());
                    }
                }
            }
            HubEvent::Reply { request, result } => {
                if let Err(code) = &result {
                    self.last_error = Some(code.clone());
                }
                let result = result.map_err(|code| HubError::from_code(&code).to_lobby());
                let request_id = RequestId(request);
                let entered = result.as_ref().ok().copied();
                match self.pending.remove(&request) {
                    Some(Pending::Create) => self.event(LobbyEvent::Created {
                        request: request_id,
                        result,
                    }),
                    Some(Pending::Join) => self.event(LobbyEvent::Entered {
                        request: request_id,
                        result,
                    }),
                    Some(Pending::List(_)) => {
                        // A list the hub refused (its request policy, ADR-11065).
                        if let Err(e) = result {
                            self.event(LobbyEvent::List {
                                request: request_id,
                                result: Err(e),
                            });
                        }
                        return;
                    }
                    None => return,
                }
                // A lobby whose session was already confirmed: the member learns where it is now.
                if let Some(lobby) = entered
                    && let Some(server) = self.rooms.get(&lobby).and_then(|r| r.server)
                {
                    self.event(LobbyEvent::ServerSet { lobby, server });
                }
            }
            HubEvent::ListDone { request } => {
                if let Some(Pending::List(query)) = self.pending.remove(&request) {
                    let infos: Vec<LobbyInfo> = self.directory.values().map(HubLobbyCard::to_info).collect();
                    let result = Ok(query.evaluate(&infos));
                    self.event(LobbyEvent::List {
                        request: RequestId(request),
                        result,
                    });
                }
            }
            HubEvent::Directory(page) => self.apply_page(page),
            HubEvent::Room(room) => {
                // A room for a lobby the client already holds is a resync after a gap (ADR-8633):
                // its data may have moved, so the game is told.
                let lobby = room.lobby;
                let resync = self.rooms.contains_key(&lobby);
                self.apply_room(room);
                if resync {
                    self.event(LobbyEvent::DataChanged { lobby, member: None });
                }
            }
            HubEvent::MemberJoined {
                lobby,
                member,
                handle,
            } => {
                if let Some(room) = self.rooms.get_mut(&lobby)
                    && !room.has_member(member)
                    && room.members.len() < MAX_LOBBY_MEMBERS as usize
                {
                    room.members.push(LobbyMember {
                        id: member,
                        name: handle,
                        data: BTreeMap::new(),
                    });
                    room.member_count = room.members.len() as u32;
                    self.event(LobbyEvent::MemberJoined { lobby, member });
                }
            }
            HubEvent::MemberLeft { lobby, member } => {
                if let Some(room) = self.rooms.get_mut(&lobby) {
                    room.members.retain(|m| m.id != member);
                    room.member_count = room.members.len() as u32;
                    self.event(LobbyEvent::MemberLeft { lobby, member });
                }
            }
            HubEvent::Data { lobby, key, value } => {
                if let Some(room) = self.rooms.get_mut(&lobby) {
                    apply_data(&mut room.data, key, value);
                    self.event(LobbyEvent::DataChanged { lobby, member: None });
                }
            }
            HubEvent::MemberData {
                lobby,
                member,
                key,
                value,
            } => {
                if let Some(m) = self
                    .rooms
                    .get_mut(&lobby)
                    .and_then(|r| r.members.iter_mut().find(|m| m.id == member))
                {
                    apply_data(&mut m.data, key, value);
                    self.event(LobbyEvent::DataChanged {
                        lobby,
                        member: Some(member),
                    });
                }
            }
            HubEvent::Joinable { lobby, joinable } => {
                if let Some(room) = self.rooms.get_mut(&lobby) {
                    room.joinable = joinable;
                    self.event(LobbyEvent::DataChanged { lobby, member: None });
                }
            }
            HubEvent::OwnerChanged { lobby, owner } => {
                if let Some(room) = self.rooms.get_mut(&lobby) {
                    room.owner = owner;
                    self.event(LobbyEvent::OwnerChanged { lobby, owner });
                }
            }
            HubEvent::ServerSet { lobby, server } => {
                if let Some(room) = self.rooms.get_mut(&lobby) {
                    room.server = server;
                    match server {
                        Some(s) => {
                            room.data.insert(keys::SERVER.to_owned(), s.to_key());
                            self.event(LobbyEvent::ServerSet { lobby, server: s });
                        }
                        None => {
                            room.data.remove(keys::SERVER);
                            self.event(LobbyEvent::DataChanged { lobby, member: None });
                        }
                    }
                }
            }
            HubEvent::Chat {
                scope,
                from,
                from_handle,
                text,
            } => match scope {
                ChatScope::Lobby(lobby) => {
                    if self.rooms.contains_key(&lobby) {
                        self.event(LobbyEvent::Chat { lobby, from, text });
                    }
                }
                ChatScope::Global => {
                    if self.global_chat.len() >= MAX_GLOBAL_CHAT {
                        self.global_chat.pop_front();
                    }
                    self.global_chat.push_back((from, from_handle, text));
                }
            },
            HubEvent::Invite(card) => {
                self.invites.retain(|c| c.lobby != card.lobby);
                if self.invites.len() >= MAX_INVITES {
                    self.invites.pop_front();
                }
                self.invites.push_back(card);
            }
            HubEvent::Left { lobby, reason } => {
                self.assigned.remove(&lobby);
                if self.rooms.remove(&lobby).is_some() {
                    self.event(LobbyEvent::Left { lobby, reason });
                }
            }
            HubEvent::ReachAsk {
                lobby,
                member,
                handle,
                identity,
                offer,
            } => {
                if !self.rooms.contains_key(&lobby) {
                    return;
                }
                if self.auto_approve {
                    let approve = HubRequest::Approve {
                        lobby,
                        member,
                        approve: true,
                    };
                    if let Err(e) = self.transmit(approve) {
                        self.last_error = Some(e.to_string());
                    }
                    return;
                }
                self.asks.retain(|a| !(a.lobby == lobby && a.member == member));
                if self.asks.len() >= MAX_REACH {
                    self.asks.pop_front();
                }
                self.asks.push_back(ReachAsk {
                    lobby,
                    member,
                    handle,
                    identity,
                    offer,
                });
            }
            HubEvent::Plan(plan) => {
                if self.rooms.contains_key(&plan.lobby) {
                    if self.plans.len() >= MAX_REACH {
                        self.plans.pop_front();
                    }
                    self.plans.push_back(plan);
                }
            }
            HubEvent::ReachDenied { .. } => {
                self.last_error = Some(HubError::ReachDenied.code().to_owned());
            }
            HubEvent::Reached {
                lobby, member, path, ..
            } => {
                if self.rooms.contains_key(&lobby) {
                    self.event(LobbyEvent::Reached { lobby, member, path });
                }
            }
            HubEvent::Refused { code } if self.probing_v3 && code == HubError::NeedsWireV2.code() => {
                // A hub that knows generation 2 only refused the generation-3 announcement; the
                // link stays on generation 2 and no notice will come.
                self.probing_v3 = false;
            }
            HubEvent::Notice(notice) => {
                self.probing_v3 = false;
                if notice != self.operator_notice {
                    self.operator_notice = notice.clone();
                    // Only the latest operator notice matters: an older one still queued goes.
                    self.notices.retain(|n| !matches!(n, HubNotice::Operator(_)));
                    self.push_notice(HubNotice::Operator(notice));
                }
            }
            HubEvent::Refused { code } => {
                if self.member.is_none() {
                    // The hello was refused: no session will come on this link.
                    self.client.disconnect();
                    self.end(code.clone());
                }
                self.last_error = Some(code);
            }
            HubEvent::ServerOnline(notice) => self.push_notice(HubNotice::ServerOnline(notice)),
            HubEvent::ServerOffline(notice) => self.push_notice(HubNotice::ServerOffline(notice)),
            HubEvent::LobbyAssigned { lobby, owner } => {
                self.note_assigned(lobby);
                self.push_notice(HubNotice::LobbyAssigned { lobby, owner });
            }
            HubEvent::GraceStarted { lobby, deadline_ms } => {
                self.push_notice(HubNotice::GraceStarted { lobby, deadline_ms });
            }
            HubEvent::GraceEnded { lobby } => {
                self.assigned.remove(&lobby);
                if self.rooms.remove(&lobby).is_some() {
                    self.event(LobbyEvent::Left {
                        lobby,
                        reason: LeaveReason::Lost,
                    });
                }
                self.push_notice(HubNotice::GraceEnded { lobby });
            }
            HubEvent::BindingChanged {
                server_key,
                serial,
                state,
            } => self.push_notice(HubNotice::BindingChanged {
                server_key,
                serial,
                state,
            }),
            HubEvent::SessionConfirmed { lobby, confirmed } => {
                self.push_notice(HubNotice::SessionConfirmed { lobby, confirmed });
            }
        }
    }

    fn apply_page(&mut self, page: DirectoryPage) {
        if page.reset {
            self.directory.clear();
            self.players.clear();
            self.servers.clear();
        }
        // Removals first: a page that drops and adds rows makes room before it fills.
        for id in page.removed_players {
            self.players.remove(&id);
        }
        for row in page.players {
            if let Some(held) = self.players.get_mut(&row.member) {
                *held = row;
            } else if self.players.len() < self.limits.max_players {
                self.players.insert(row.member, row);
            } else {
                self.drops.players += 1;
            }
        }
        for id in page.removed_lobbies {
            self.directory.remove(&id);
        }
        for card in page.lobbies {
            if let Some(held) = self.directory.get_mut(&card.id) {
                *held = card;
            } else if self.directory.len() < self.limits.max_directory {
                self.directory.insert(card.id, card);
            } else {
                self.drops.directory += 1;
            }
        }
        if page.done {
            self.dir_gen = page.dir_gen;
            self.presence_gen = page.presence_gen;
            self.servers = page.servers;
        }
    }

    fn apply_room(&mut self, room: RoomState) {
        if !self.rooms.contains_key(&room.lobby) && self.rooms.len() >= self.limits.max_rooms {
            self.drops.rooms += 1;
            return;
        }
        let members: Vec<LobbyMember> = room
            .members
            .into_iter()
            .map(|(id, name, data)| LobbyMember { id, name, data })
            .collect();
        let info = LobbyInfo {
            id: room.lobby,
            owner: room.owner,
            visibility: room.visibility,
            max_members: room.max_members,
            joinable: room.joinable,
            member_count: members.len() as u32,
            members,
            data: room.data,
            server: room.server,
        };
        // A used invite is spent.
        self.invites.retain(|c| c.lobby != room.lobby);
        self.rooms.insert(room.lobby, info);
    }
}

impl<S: DatagramSocket> Drop for HubLobbyBackend<S> {
    /// The goodbye: the hub drops the session at once.
    fn drop(&mut self) {
        self.lock().goodbye();
    }
}

/// The code a link ends with after [`HubLobbyBackend::close`] or [`HubLobbyBackend::goodbye`].
pub const HUB_CLOSED: &str = "hub_closed";

/// Applies one data write to a mirrored row. A new key past [`MAX_KEYS`] is dropped: no hub holds
/// more on one row, so only a hostile one sends it.
fn apply_data(data: &mut BTreeMap<String, String>, key: String, value: Option<String>) {
    match value {
        Some(v) => {
            if data.contains_key(&key) || data.len() < MAX_KEYS {
                data.insert(key, v);
            }
        }
        None => {
            data.remove(&key);
        }
    }
}

/// The request id a [`HubListOnce`] sends.
const LIST_ONCE_REQUEST: u64 = 1;

/// A session-free directory query (ADR-11065): connects (sealed, pinned to the hub's
/// key), sends one `ListOnce` instead of a `Hello`, collects the lobby cards, says goodbye. The hub
/// allocates no session and no presence row, so a server-list opening costs it one handshake and
/// one answer, and nothing lingers after it.
///
/// Drive it with [`HubListOnce::pump`] on a clock until [`HubListOnce::take_result`] returns, or use
/// the blocking [`HubLobbyBackend::list_once`].
pub struct HubListOnce<S: DatagramSocket> {
    client: NetClient<HubWire, S>,
    query: LobbyQuery,
    timeout_ms: u64,
    deadline_ms: Option<u64>,
    sent: bool,
    finished: bool,
    /// The answer's cards, at most `max_cards`.
    cards: BTreeMap<LobbyId, HubLobbyCard>,
    /// Most cards kept ([`HubClientLimits::max_directory`]).
    max_cards: usize,
    dir_gen: u64,
    result: Option<Result<Vec<HubLobbyCard>, HubError>>,
}

impl<S: DatagramSocket> std::fmt::Debug for HubListOnce<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubListOnce")
            .field("sent", &self.sent)
            .field("cards", &self.cards.len())
            .field("done", &self.result.is_some())
            .finish_non_exhaustive()
    }
}

impl<S: DatagramSocket> HubListOnce<S> {
    /// Starts the query. `config.server_key` must be pinned ([`HubError::KeyUnpinned`]);
    /// `config.handle` is only the link's name (an empty one is fine); `config.link` tunes the
    /// endpoint. Cards past [`HubClientLimits::max_directory`] of `config.limits` are dropped. The
    /// answer must arrive within `timeout_ms` of the first [`HubListOnce::pump`]
    /// ([`HubError::Timeout`]).
    ///
    /// # Errors
    ///
    /// [`HubError::KeyUnpinned`], or the query does not validate ([`HubError::Lobby`]).
    pub fn start(
        socket: S,
        hub: SocketAddr,
        config: &HubClientConfig,
        query: &LobbyQuery,
        timeout_ms: u64,
    ) -> Result<Self, HubError> {
        let key = config.server_key.ok_or(HubError::KeyUnpinned)?;
        query.validate()?;
        let name =
            super::clean_handle(&config.handle, super::HANDLE_LIMIT_BYTES).unwrap_or_else(|_| "list".into());
        let link = ClientConfig {
            name,
            crypto: CryptoMode::Required,
            server_key: Some(key),
            ..config.link.clone()
        };
        let client = NetClient::connect(socket, hub, link, &()).map_err(|_| HubError::Disconnected)?;
        Ok(Self {
            client,
            query: query.clone(),
            timeout_ms,
            deadline_ms: None,
            sent: false,
            finished: false,
            cards: BTreeMap::new(),
            max_cards: config.limits.max_directory,
            dir_gen: 0,
            result: None,
        })
    }

    /// Receives, sends and checks the timeout at `now_ms`. A finished query stays finished
    /// after its result is taken; later pumps do nothing.
    pub fn pump(&mut self, now_ms: u64) {
        if self.finished {
            return;
        }
        let _span = tracing::trace_span!("lobby_hub_list_once_pump").entered();
        let deadline = *self
            .deadline_ms
            .get_or_insert_with(|| now_ms.saturating_add(self.timeout_ms));
        self.client.receive(now_ms);
        while let Some(e) = self.client.poll_event() {
            if self.result.is_some() {
                continue;
            }
            match e {
                ClientEvent::Connected { .. } => {
                    let rq = HubMessage::Request(HubRequest::ListOnce {
                        request: LIST_ONCE_REQUEST,
                    });
                    match self.client.send(Channel::GAME_RPC, &rq) {
                        Ok(()) => self.sent = true,
                        Err(_) => self.finish(Err(HubError::Disconnected)),
                    }
                }
                ClientEvent::Ended(end) => {
                    let error = match end {
                        ClientEnd::ServerKeyMismatch => HubError::KeyMismatch,
                        _ => HubError::Disconnected,
                    };
                    self.finish(Err(error));
                }
                ClientEvent::Message {
                    message: HubMessage::Event(ev),
                    ..
                } => self.apply(ev),
                _ => {}
            }
        }
        if self.result.is_none() && now_ms >= deadline {
            self.finish(Err(HubError::Timeout));
        }
        self.client.flush(now_ms);
    }

    /// The answer once it is in: the cards the query matched, in the query's order. Taken once.
    pub fn take_result(&mut self) -> Option<Result<Vec<HubLobbyCard>, HubError>> {
        self.result.take()
    }

    /// Whether the query finished (answered, refused, ended or timed out) and the result was not
    /// taken yet.
    pub fn is_done(&self) -> bool {
        self.result.is_some()
    }

    /// The directory generation the answer was at.
    pub fn dir_generation(&self) -> u64 {
        self.dir_gen
    }

    fn apply(&mut self, ev: HubEvent) {
        match ev {
            HubEvent::Directory(page) => {
                if page.reset {
                    self.cards.clear();
                }
                for id in page.removed_lobbies {
                    self.cards.remove(&id);
                }
                for card in page.lobbies {
                    if self.cards.contains_key(&card.id) || self.cards.len() < self.max_cards {
                        self.cards.insert(card.id, card);
                    }
                }
                if page.done {
                    self.dir_gen = page.dir_gen;
                }
            }
            HubEvent::ListDone { request } if request == LIST_ONCE_REQUEST => {
                let infos: Vec<LobbyInfo> = self.cards.values().map(HubLobbyCard::to_info).collect();
                let cards = self
                    .query
                    .evaluate(&infos)
                    .into_iter()
                    .filter_map(|info| self.cards.get(&info.id).cloned())
                    .collect();
                self.finish(Ok(cards));
            }
            HubEvent::Reply {
                request,
                result: Err(code),
            } if request == LIST_ONCE_REQUEST => self.finish(Err(HubError::from_code(&code))),
            HubEvent::Refused { code } => self.finish(Err(HubError::from_code(&code))),
            _ => {}
        }
    }

    /// Records the result and says goodbye (flushed at the end of this pump).
    fn finish(&mut self, result: Result<Vec<HubLobbyCard>, HubError>) {
        if !self.finished {
            self.finished = true;
            self.result = Some(result);
        }
        self.client.disconnect();
    }
}

impl<S: DatagramSocket> Drop for HubListOnce<S> {
    fn drop(&mut self) {
        if self.client.is_connected() {
            self.client.disconnect();
            self.client.flush(self.deadline_ms.unwrap_or(0));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S: DatagramSocket> HubLobbyBackend<S> {
    /// The server list in one call (ADR-11065): a [`HubListOnce`] driven on a monotonic
    /// clock until the cards arrive or `timeout_ms` passes, sleeping 1 ms between pumps. The hub
    /// holds no session for it. Blocks the calling thread: run it off the frame thread. Not on
    /// wasm32 (no blocking clock there; drive a [`HubListOnce`] instead).
    ///
    /// # Errors
    ///
    /// As [`HubListOnce::start`]; [`HubError::Timeout`]; [`HubError::Disconnected`] or
    /// [`HubError::KeyMismatch`] when the link ends; the hub's refusal (a policy code arrives as
    /// [`HubError::Lobby`] with [`LobbyError::Platform`] holding it; [`HubError::sent_code`]).
    pub fn list_once(
        socket: S,
        hub: SocketAddr,
        config: &HubClientConfig,
        query: &LobbyQuery,
        timeout_ms: u64,
    ) -> Result<Vec<HubLobbyCard>, HubError> {
        let mut once = HubListOnce::start(socket, hub, config, query, timeout_ms)?;
        let start = Instant::now();
        loop {
            let now = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            once.pump(now);
            if let Some(result) = once.take_result() {
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

impl<S: DatagramSocket + Send> LobbyBackend for HubLobbyBackend<S> {
    fn name(&self) -> &'static str {
        "hub"
    }

    fn local_member(&self) -> Option<MemberId> {
        self.lock().member
    }

    fn create(&self, spec: &LobbySpec) -> Result<RequestId, LobbyError> {
        check_spec(spec)?;
        let mut inner = self.lock();
        if !inner.rooms.is_empty() {
            return Err(LobbyError::AlreadyInLobby);
        }
        inner.request(Pending::Create, |request| HubRequest::Create {
            request,
            visibility: spec.visibility,
            max_members: spec.max_members,
            joinable: spec.joinable,
            data: spec.data.clone(),
        })
    }

    fn join(&self, lobby: LobbyId) -> Result<RequestId, LobbyError> {
        let mut inner = self.lock();
        let token = inner.invites.iter().find(|c| c.lobby == lobby).map(|c| c.token);
        inner.request(Pending::Join, |request| HubRequest::Join {
            request,
            lobby,
            token,
        })
    }

    fn leave(&self, lobby: LobbyId) {
        let mut inner = self.lock();
        if inner.rooms.contains_key(&lobby) {
            let _ = inner.send(HubRequest::Leave { lobby });
        }
    }

    fn request_list(&self, query: &LobbyQuery) -> Result<RequestId, LobbyError> {
        query.validate()?;
        let mut inner = self.lock();
        let (dir_gen, presence_gen) = (inner.dir_gen, inner.presence_gen);
        inner.request(Pending::List(query.clone()), |request| HubRequest::List {
            request,
            dir_gen,
            presence_gen,
        })
    }

    fn lobby(&self, lobby: LobbyId) -> Option<LobbyInfo> {
        self.lock().rooms.get(&lobby).cloned()
    }

    fn still_in(&self, lobby: LobbyId) -> bool {
        self.lock().rooms.contains_key(&lobby)
    }

    fn set_data(&self, lobby: LobbyId, key: &str, value: Option<&str>) -> Result<(), LobbyError> {
        check_key(key)?;
        if let Some(v) = value {
            check_value(v)?;
        }
        let mut inner = self.lock();
        inner.owned(lobby)?;
        inner.send(HubRequest::SetData {
            lobby,
            key: key.to_owned(),
            value: value.map(str::to_owned),
        })
    }

    fn set_member_data(&self, lobby: LobbyId, key: &str, value: Option<&str>) -> Result<(), LobbyError> {
        check_key(key)?;
        if let Some(v) = value {
            check_value(v)?;
        }
        let mut inner = self.lock();
        inner.member_of(lobby)?;
        inner.send(HubRequest::SetMemberData {
            lobby,
            key: key.to_owned(),
            value: value.map(str::to_owned),
        })
    }

    fn set_joinable(&self, lobby: LobbyId, joinable: bool) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.owned(lobby)?;
        inner.send(HubRequest::SetJoinable { lobby, joinable })
    }

    fn set_server(&self, lobby: LobbyId, server: LobbyServer) -> Result<(), LobbyError> {
        let mut inner = self.lock();
        inner.owned(lobby)?;
        inner.send(HubRequest::SetServer {
            lobby,
            server: Some(server),
        })
    }

    fn send_chat(&self, lobby: LobbyId, text: &str) -> Result<(), LobbyError> {
        check_chat(text)?;
        let mut inner = self.lock();
        inner.member_of(lobby)?;
        inner.send(HubRequest::Chat {
            scope: ChatScope::Lobby(lobby),
            text: text.to_owned(),
        })
    }

    fn poll(&self) -> Vec<LobbyEvent> {
        let mut inner = self.lock();
        let now = inner.clock.now_ms();
        inner.pump(now);
        inner.events.drain(..).collect()
    }
}

#[cfg(test)]
mod clock_tests {
    use super::HubClock;

    /// ADR-8891: the default clock of a target without std's monotonic clock (wasm32, where
    /// `Instant::now` panics) is a manual clock the host advances, never `Instant`.
    #[test]
    fn a_target_without_a_monotonic_clock_defaults_to_a_manual_clock() {
        let clock = HubClock::for_target(false);
        assert!(matches!(clock, HubClock::Manual(_)), "{clock:?}");
        assert_eq!(clock.now_ms(), 0);
        clock.set_ms(1_250);
        assert_eq!(clock.now_ms(), 1_250);
        assert!(matches!(HubClock::for_target(true), HubClock::Monotonic(_)));
    }

    /// The host's default is still monotonic (every native target has the clock).
    #[test]
    fn the_native_default_is_monotonic() {
        assert!(matches!(HubClock::default(), HubClock::Monotonic(_)));
    }
}

#[cfg(test)]
mod wire_gate_tests {
    use std::net::SocketAddr;

    use super::{HubClientConfig, HubClock, HubLobbyBackend, HubRequest};
    use crate::crypto::ServerIdentity;
    use crate::lobby::hub::hub_wire_from_game_version;
    use crate::lobby::{LobbyError, LobbyId};
    use crate::socket::LoopbackNet;

    fn backend() -> HubLobbyBackend<crate::socket::LoopbackSocket> {
        let net = LoopbackNet::new();
        let socket = net.bind(SocketAddr::from(([192, 0, 2, 40], 1))).expect("bind");
        let key = ServerIdentity::from_private([7; 32]).expect("curve").public();
        HubLobbyBackend::connect(
            socket,
            SocketAddr::from(([192, 0, 2, 9], 7810)),
            HubClientConfig {
                handle: "ann".into(),
                server_key: Some(key),
                clock: HubClock::manual(0),
                ..HubClientConfig::default()
            },
        )
        .expect("client")
    }

    /// A v2 client that has seen a v1 hub (empty game version) gets `hub_needs_wire_v2` and
    /// does not attempt a send. A send would fail as `hub_send_failed` because the link is down.
    #[test]
    fn a_v1_hub_refuses_a_v2_call_before_any_byte_is_sent() {
        let backend = backend();
        backend.note_hub_game_version("");
        let mut inner = backend.lock();
        assert_eq!(inner.hub_wire, hub_wire_from_game_version(""));
        let err = inner
            .transmit(HubRequest::CloseLobby { lobby: LobbyId(1) })
            .expect_err("refused");
        assert_eq!(err, LobbyError::Platform("hub_needs_wire_v2".into()));
        assert_eq!(inner.last_error.as_deref(), Some("hub_needs_wire_v2"));
    }

    /// Game version `"2"` opens the gate. The link is not up, so the attempt is a send failure,
    /// which is how this test shows the bytes were not refused locally.
    #[test]
    fn a_v2_hub_lets_the_call_reach_the_socket() {
        let backend = backend();
        backend.note_hub_game_version("2");
        let mut inner = backend.lock();
        assert_eq!(inner.hub_wire, 2);
        let err = inner
            .transmit(HubRequest::CloseLobby { lobby: LobbyId(1) })
            .expect_err("not connected");
        let LobbyError::Platform(code) = err else {
            panic!("a platform error");
        };
        assert!(code.starts_with("hub_send_failed"), "{code}");
    }

    #[test]
    fn two_dot_zero_stays_on_wire_1() {
        let backend = backend();
        backend.note_hub_game_version("2.0");
        assert_eq!(backend.lock().hub_wire, 1);
    }

    /// `relay_only` is a version-2 tail on `Offer` and `AskReach`. A v0.7.0 hub rejects that
    /// trailing byte (`message_malformed`) and, after enough of them, drops the link. The client
    /// refuses locally with `hub_needs_wire_v2` and sends nothing. A version-1 offer still attempts
    /// the send.
    #[test]
    fn a_v1_hub_refuses_a_relay_only_offer_before_any_byte_is_sent() {
        let backend = backend();
        backend.note_hub_game_version("");
        let mut inner = backend.lock();
        let plain = inner
            .transmit(HubRequest::Offer {
                lobby: LobbyId(1),
                offer: crate::lobby::hub::ReachOffer::default(),
            })
            .expect_err("link is down");
        let LobbyError::Platform(code) = plain else {
            panic!("a platform error");
        };
        assert!(
            code.starts_with("hub_send_failed"),
            "a version-1 offer is still sent, got {code}"
        );

        let flagged = inner
            .transmit(HubRequest::AskReach {
                lobby: LobbyId(1),
                offer: crate::lobby::hub::ReachOffer {
                    relay_only: true,
                    ..crate::lobby::hub::ReachOffer::default()
                },
            })
            .expect_err("refused");
        assert_eq!(flagged, LobbyError::Platform("hub_needs_wire_v2".into()));
        assert_eq!(inner.last_error.as_deref(), Some("hub_needs_wire_v2"));
    }
}

#[cfg(test)]
mod mirror_cap_tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::net::SocketAddr;

    use super::{HubClientConfig, HubClientLimits, HubClock, HubLinkState, HubLobbyBackend, HubMirrorDrops};
    use crate::cc::RateConfig;
    use crate::connection::{Channel, LinkConfig, SendError};
    use crate::crypto::{CryptoMode, PlayerIdentity, ServerIdentity};
    use crate::lobby::hub::{
        DirectoryPage, HubEvent, HubLobbyCard, HubMessage, HubPresence, HubRequest, HubWire, LobbyKind,
        PresenceRow, RoomState,
    };
    use crate::lobby::{LobbyId, LobbyVisibility, MemberId};
    use crate::server::{NetServer, ServerConfig, ServerEvent};
    use crate::socket::{LoopbackNet, LoopbackSocket};

    const STEP_MS: u64 = 10;
    const FLOOD: u64 = 100_000;
    const CARDS_PER_PAGE: u64 = 1024;
    const ROWS_PER_PAGE: u64 = 4096;
    const ROOMS: u64 = 300;
    const DIR_GEN: u64 = 7;
    const PRESENCE_GEN: u64 = 9;

    fn hub_addr() -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 9], 7811))
    }

    fn card(id: u64) -> HubLobbyCard {
        HubLobbyCard {
            id: LobbyId(id),
            owner: MemberId(id),
            owner_handle: "o".into(),
            visibility: LobbyVisibility::Public,
            max_members: 8,
            member_count: 1,
            joinable: true,
            data: BTreeMap::new(),
            kind: LobbyKind::Listen,
            relay_only: false,
            capacity: 0,
            load: 0,
        }
    }

    /// A one-shot query mirrors no more cards than a session does, page after page, and a removal
    /// makes room.
    #[test]
    fn list_once_holds_at_most_the_directory_cap() {
        let net = LoopbackNet::new();
        let key = ServerIdentity::from_private([0x54; 32]).expect("curve").public();
        let mut list = super::HubListOnce::start(
            net.bind(SocketAddr::from(([192, 0, 2, 43], 6402))).expect("bind"),
            hub_addr(),
            &HubClientConfig {
                server_key: Some(key),
                limits: HubClientLimits {
                    max_directory: 3,
                    ..HubClientLimits::default()
                },
                ..HubClientConfig::default()
            },
            &crate::lobby::LobbyQuery::default(),
            1_000,
        )
        .expect("starts");
        let page = |lobbies: Vec<HubLobbyCard>, removed_lobbies: Vec<LobbyId>| {
            HubEvent::Directory(DirectoryPage {
                lobbies,
                removed_lobbies,
                ..DirectoryPage::default()
            })
        };
        for start in [0, 10, 20] {
            list.apply(page((start..start + 10).map(card).collect(), Vec::new()));
        }
        assert_eq!(list.cards.len(), 3);
        list.apply(page(vec![card(99)], vec![LobbyId(0)]));
        assert_eq!(list.cards.len(), 3);
        assert!(list.cards.contains_key(&LobbyId(99)));
        list.apply(HubEvent::ListDone {
            request: super::LIST_ONCE_REQUEST,
        });
        assert_eq!(list.take_result().expect("done").expect("cards").len(), 3);
    }

    fn row(id: u64) -> PresenceRow {
        PresenceRow {
            member: MemberId(id),
            handle: "p".into(),
            presence: HubPresence::Menu,
            lobby: None,
        }
    }

    fn room(id: u64) -> RoomState {
        RoomState {
            lobby: LobbyId(id),
            owner: MemberId(id),
            visibility: LobbyVisibility::Public,
            max_members: 8,
            joinable: true,
            data: BTreeMap::new(),
            members: vec![(MemberId(id), "o".into(), BTreeMap::new())],
            server: None,
            kind: LobbyKind::Listen,
            relay_only: false,
            capacity: 0,
            load: 0,
        }
    }

    /// The flood a rogue or broken hub sends after `Welcome`: 100,000 lobby cards and 100,000
    /// presence rows in wire-sized pages (the first resets the mirror), 300 whole rooms, then a
    /// delta that removes one held card and adds a new one, a room update for a held lobby, and
    /// the closing page with the generations.
    fn flood() -> VecDeque<HubEvent> {
        let mut out = VecDeque::new();
        let mut first = true;
        for start in (1..=FLOOD).step_by(CARDS_PER_PAGE as usize) {
            let page = DirectoryPage {
                reset: first,
                lobbies: (start..(start + CARDS_PER_PAGE).min(FLOOD + 1))
                    .map(card)
                    .collect(),
                ..DirectoryPage::default()
            };
            first = false;
            out.push_back(HubEvent::Directory(page));
        }
        for start in (1..=FLOOD).step_by(ROWS_PER_PAGE as usize) {
            let page = DirectoryPage {
                players: (start..(start + ROWS_PER_PAGE).min(FLOOD + 1)).map(row).collect(),
                ..DirectoryPage::default()
            };
            out.push_back(HubEvent::Directory(page));
        }
        for id in 1..=ROOMS {
            out.push_back(HubEvent::Room(room(id)));
        }
        out.push_back(HubEvent::Room(room(1)));
        out.push_back(HubEvent::Directory(DirectoryPage {
            dir_gen: DIR_GEN,
            presence_gen: PRESENCE_GEN,
            done: true,
            removed_lobbies: vec![LobbyId(1)],
            lobbies: vec![card(FLOOD + 1)],
            removed_players: vec![MemberId(1)],
            players: vec![row(FLOOD + 1)],
            ..DirectoryPage::default()
        }));
        out
    }

    /// Acceptance: a hub that sends 100,000 directory rows (and as many presence rows, and more
    /// rooms than the room cap) leaves the client holding at most each cap, with every refused
    /// entry counted. Held entries still update and remove at the cap.
    #[test]
    fn a_directory_flood_is_held_to_the_caps_and_the_drops_are_counted() {
        let net = LoopbackNet::new();
        let identity = ServerIdentity::from_private([0x51; 32]).expect("curve");
        let key = identity.public();
        let mut rogue: NetServer<HubWire, LoopbackSocket> = NetServer::new(
            net.bind(hub_addr()).expect("bind"),
            ServerConfig {
                identity: Some(identity),
                crypto: CryptoMode::Required,
                // A scripted hub: it sends as fast as the reliable window allows, with no rate
                // controller holding it to an app-limited estimate on this zero-RTT test clock.
                link: LinkConfig {
                    rate: RateConfig {
                        enabled: false,
                        ..RateConfig::default()
                    },
                    message_caps: false,
                    ..LinkConfig::default()
                },
                ..ServerConfig::default()
            },
        );
        let clock = HubClock::manual(0);
        let player = PlayerIdentity::from_private([0x52; 32]).expect("curve");
        let client = HubLobbyBackend::connect(
            net.bind(SocketAddr::from(([192, 0, 2, 41], 6400))).expect("bind"),
            hub_addr(),
            HubClientConfig {
                handle: "ann".into(),
                server_key: Some(key),
                clock: clock.clone(),
                identity: Some(player.clone()),
                ..HubClientConfig::default()
            },
        )
        .expect("client");

        let limits = HubClientLimits::default();
        let mut pending: Option<VecDeque<HubEvent>> = None;
        let mut target = None;
        let mut now = 0;
        for _ in 0..30_000 {
            now += STEP_MS;
            clock.set_ms(now);
            let _ = crate::lobby::LobbyBackend::poll(&client);
            rogue.update(now);
            while let Some(event) = rogue.poll_event() {
                if let ServerEvent::Message {
                    peer,
                    message: HubMessage::Request(HubRequest::Hello { .. }),
                    ..
                } = event
                {
                    let welcome = HubEvent::Welcome {
                        member: MemberId(1),
                        handle: "ann".into(),
                        idle_ms: 30_000,
                        identity: player.public(),
                    };
                    rogue
                        .send(peer, Channel::GAME_RPC, &HubMessage::Event(welcome))
                        .expect("send");
                    pending = Some(flood());
                    target = Some(peer);
                }
            }
            if let (Some(queue), Some(peer)) = (pending.as_mut(), target) {
                while let Some(event) = queue.front() {
                    match rogue.send(peer, Channel::GAME_RPC, &HubMessage::Event(event.clone())) {
                        Ok(()) => {
                            queue.pop_front();
                        }
                        Err(SendError::Backpressure(_)) => break,
                        Err(e) => panic!("rogue send: {e:?}"),
                    }
                }
            }
            rogue.flush(now);
            if pending.as_ref().is_some_and(VecDeque::is_empty)
                && client.generations() == (DIR_GEN, PRESENCE_GEN)
            {
                break;
            }
        }
        assert_eq!(client.link_state(), HubLinkState::Connected);
        assert!(
            pending.as_ref().is_some_and(VecDeque::is_empty),
            "the whole flood was sent"
        );
        assert_eq!(client.generations(), (DIR_GEN, PRESENCE_GEN), "and applied");

        assert_eq!(client.directory_len(), limits.max_directory);
        assert_eq!(client.players_len(), limits.max_players);
        assert_eq!(client.rooms_len(), limits.max_rooms);
        assert_eq!(client.directory().len(), limits.max_directory);
        let expected = HubMirrorDrops {
            directory: FLOOD - limits.max_directory as u64,
            players: FLOOD - limits.max_players as u64,
            rooms: ROOMS - limits.max_rooms as u64,
        };
        assert_eq!(client.mirror_drops(), expected);

        // At the cap, a removal makes room for a new entry: card 1 left, the new card is held.
        let ids: Vec<LobbyId> = client.directory().iter().map(|c| c.id).collect();
        assert!(!ids.contains(&LobbyId(1)));
        assert!(ids.contains(&LobbyId(FLOOD + 1)));
        let members: Vec<MemberId> = client.players().iter().map(|r| r.member).collect();
        assert!(!members.contains(&MemberId(1)));
        assert!(members.contains(&MemberId(FLOOD + 1)));
        // The first rooms are held; the ones past the cap are not.
        assert!(crate::lobby::LobbyBackend::lobby(&client, LobbyId(1)).is_some());
        assert!(crate::lobby::LobbyBackend::lobby(&client, LobbyId(ROOMS)).is_none());
    }

    /// Caps of zero hold nothing and count everything; a reset page does not clear the counts.
    #[test]
    fn caps_apply_page_by_page_and_counts_survive_a_reset() {
        let net = LoopbackNet::new();
        let key = ServerIdentity::from_private([0x53; 32]).expect("curve").public();
        let limits = HubClientLimits {
            max_directory: 2,
            max_players: 0,
            max_rooms: 1,
        };
        let client = HubLobbyBackend::connect(
            net.bind(SocketAddr::from(([192, 0, 2, 42], 6401))).expect("bind"),
            hub_addr(),
            HubClientConfig {
                handle: "ann".into(),
                server_key: Some(key),
                clock: HubClock::manual(0),
                limits,
                ..HubClientConfig::default()
            },
        )
        .expect("client");
        let mut inner = client.lock();
        inner.apply_page(DirectoryPage {
            reset: true,
            lobbies: (1..=5).map(card).collect(),
            players: (1..=3).map(row).collect(),
            ..DirectoryPage::default()
        });
        assert_eq!((inner.directory.len(), inner.players.len()), (2, 0));
        let mut updated = card(2);
        updated.member_count = 4;
        inner.apply_page(DirectoryPage {
            lobbies: vec![updated, card(6)],
            ..DirectoryPage::default()
        });
        assert_eq!(
            inner.directory.get(&LobbyId(2)).map(|c| c.member_count),
            Some(4),
            "held cards update"
        );
        inner.apply_page(DirectoryPage {
            reset: true,
            lobbies: vec![card(9)],
            ..DirectoryPage::default()
        });
        assert_eq!(
            inner.directory.keys().copied().collect::<Vec<_>>(),
            vec![LobbyId(9)]
        );
        inner.apply_room(room(1));
        inner.apply_room(room(2));
        inner.apply_room(room(1));
        assert_eq!(inner.rooms.len(), 1);
        let expected = HubMirrorDrops {
            directory: 4,
            players: 3,
            rooms: 1,
        };
        assert_eq!(inner.drops, expected);
    }
    /// One room takes no more members or data keys than a hub's room can hold; held rows still
    /// update.
    #[test]
    fn a_flood_of_members_and_data_in_one_room_is_held_to_the_room_bounds() {
        let net = LoopbackNet::new();
        let key = ServerIdentity::from_private([0x54; 32]).expect("curve").public();
        let client = HubLobbyBackend::connect(
            net.bind(SocketAddr::from(([192, 0, 2, 43], 6402))).expect("bind"),
            hub_addr(),
            HubClientConfig {
                handle: "ann".into(),
                server_key: Some(key),
                clock: HubClock::manual(0),
                ..HubClientConfig::default()
            },
        )
        .expect("client");
        let mut inner = client.lock();
        inner.apply_room(room(1));
        let lobby = LobbyId(1);
        for i in 0..1_000 {
            inner.apply(HubEvent::MemberJoined {
                lobby,
                member: MemberId(100 + i),
                handle: "m".into(),
            });
            inner.apply(HubEvent::Data {
                lobby,
                key: format!("k{i}"),
                value: Some("v".into()),
            });
            inner.apply(HubEvent::MemberData {
                lobby,
                member: MemberId(1),
                key: format!("k{i}"),
                value: Some("v".into()),
            });
        }
        inner.apply(HubEvent::Data {
            lobby,
            key: "k0".into(),
            value: Some("w".into()),
        });
        let held = &inner.rooms[&lobby];
        assert_eq!(held.members.len(), crate::lobby::MAX_LOBBY_MEMBERS as usize);
        assert_eq!(held.data.len(), crate::lobby::MAX_KEYS);
        assert_eq!(held.members[0].data.len(), crate::lobby::MAX_KEYS);
        assert_eq!(held.data["k0"], "w");
    }

    /// A one-shot list query keeps no more cards than its limits allow.
    #[test]
    fn a_one_shot_list_holds_to_the_directory_cap() {
        let net = LoopbackNet::new();
        let key = ServerIdentity::from_private([0x55; 32]).expect("curve").public();
        let mut once = super::HubListOnce::start(
            net.bind(SocketAddr::from(([192, 0, 2, 44], 6403))).expect("bind"),
            hub_addr(),
            &HubClientConfig {
                server_key: Some(key),
                limits: HubClientLimits {
                    max_directory: 4,
                    ..HubClientLimits::default()
                },
                ..HubClientConfig::default()
            },
            &crate::lobby::LobbyQuery::default(),
            1_000,
        )
        .expect("start");
        once.apply(HubEvent::Directory(DirectoryPage {
            reset: true,
            lobbies: (1..=10).map(card).collect(),
            ..DirectoryPage::default()
        }));
        assert_eq!(once.cards.len(), 4);
        let mut updated = card(2);
        updated.member_count = 5;
        once.apply(HubEvent::Directory(DirectoryPage {
            lobbies: vec![updated],
            ..DirectoryPage::default()
        }));
        assert_eq!(once.cards[&LobbyId(2)].member_count, 5, "held cards update");
    }
}
