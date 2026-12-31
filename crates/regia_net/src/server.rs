// SPDX-License-Identifier: MPL-2.0
//! The authoritative server endpoint.
//!
//! [`NetServer`] owns a socket, the [`Session`], one [`Connection`] per peer, the
//! [`TickDriver`] that collects player input and the outbound [`NetConditioner`]. A game loop calls
//! [`NetServer::receive`], drains [`NetServer::poll_event`], advances the simulation with
//! [`NetServer::advance_tick`], sends its state with [`NetServer::send`] and finally
//! [`NetServer::flush`]. All time is passed in as milliseconds on one monotonic clock.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::marker::PhantomData;
use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::abuse::{AbusePolicy, AbuseTable};
use crate::addr_block::{AddrBlock, same_block};
use crate::build_check::{RefusalReason, VersionExtension};
use crate::conditioner::{ConditionerConfig, NetConditioner};
use crate::connection::{
    Channel, Connection, LinkConfig, LinkFailure, MAX_RELIABLE_MESSAGE_LIMIT, ReassemblyBudget, SendError,
};
use crate::crypto::{
    self, CRYPTO_VERSION, CryptoMode, DEFAULT_HANDSHAKES_PER_S, HandshakeGovernor, KeyInit, KeyReply,
    NOISE_PATTERN, Negotiated, PLAIN_VERSION, PendingHandshake, PendingTable, RekeyPolicy, ResumeEpochs,
    ResumeInit, ResumeRefusal, ResumeReply, ResumeResponder, ResumeRetry, SEALED_RESERVED_HEADER_BYTES,
    SealedHeader, SealedKind, SecureLink, ServerIdentity, ServerKey, TicketClaims, TicketKeys,
    accept_handshake,
};
use crate::feedback::{InputArrivals, LinkFeedback};
use crate::flush_budget::{Allowance, FlushBudget, FlushMeter};
use crate::handshake::{
    Accept, CONNECTED_HEADER_BYTES, Challenge, ChallengeResponse, ConnectRequest, CookieMinter, Deny,
    DenyReason, DisconnectReason, JoinToken, PacketKind, PasswordChallenge, PeerRole, RESUME_TICKET_BYTES,
    RESUMPTION_TICKET_BYTES, connected_header, fresh_secret, split_datagram,
};
use crate::inbound::{InboundRateConfig, InboundRates, PacketVerdict, PeerInbound, PeerInboundStatus};
use crate::password::PasswordGate;
use crate::password_backoff::{PasswordBackoff, PasswordBackoffStatus, PasswordBackoffTable};
use crate::path::{CandidateLimiter, PathState};
use crate::payload::{NetCodec, NetGame, protocol_id};
use crate::payload_compress::{
    COMPRESSED_PAYLOAD_VERSION, PayloadCompression, PayloadCompressionStats, PayloadCompressionStatus,
    PayloadCompressor,
};
use crate::quality::{GradeChange, InputTotals, LinkGrade, PeerQuality, QualityTracker};
use crate::rate_limit::{ReliableSendGovernor, SourceLimiter};
use crate::resume_register::{Flight, PendingResume, ResumeRegister, ResumeTarget, ticket_id};
use crate::retry_tokens::UnconfirmedTokens;
use crate::session::{HealthPolicy, PeerId, PeerTimeout, Session, TimeoutPolicy};
use crate::socket::{DatagramSocket, MAX_DATAGRAM_BYTES};
use crate::status::{
    CryptoStatus, DiagnosticsOverlay, EndpointReport, EndpointTotals, NetAgentState, NetStatus, PeerRow,
    ServerTables,
};
use crate::tick::{InputBundle, TickDriver, TickInputs, decode_reliable_input};
use crate::ticket::{JoinTicketCheck, TicketRefused, TicketVerdict};
use crate::version_probe::{ProbeResponder, VersionMismatchReport, VersionStamp, is_probe_request};
use crate::wire::{WireError, WireReader, WireWriter, constant_time_eq};

/// A display-name hook ([`NetServer::set_display_name_check`]): gets the joining player's name and
/// returns `Err` with the deny detail to refuse it.
pub type DisplayNameCheck = dyn Fn(&str) -> Result<(), String> + Send + Sync;

/// Lane byte in front of every message inside a connection.
pub(crate) const LANE_GAME: u8 = 0;
/// Client input bundle.
pub(crate) const LANE_INPUT: u8 = 1;
/// Server tick sync.
pub(crate) const LANE_TICK_SYNC: u8 = 2;
/// One client input too large for a datagram, on the reliable channel: `tick u64 | input`
/// (ADR-7896, wire version 3).
pub(crate) const LANE_INPUT_RELIABLE: u8 = 3;
/// The channel the reliable input lane rides: the unordered inputs stream (spec 120 § 5.1), so a
/// lost input never waits behind game messages and a late one never holds the next back.
pub const RELIABLE_INPUT_CHANNEL: Channel = Channel::Stream(crate::connection::StreamId::INPUTS);
/// Server input feedback, [`crate::feedback::LinkFeedback`] (spec 120 § 6.4, ADR-8077, wire
/// version 4).
pub(crate) const LANE_LINK_FEEDBACK: u8 = 4;
/// Client clock stamp, `sent_ms u32` (wrapping milliseconds of the client's clock), every
/// [`crate::quality::QUALITY_SAMPLE_MS`] on the essential unreliable class: the server's
/// interarrival jitter of the upstream path (spec 120 § 13.1, ADR-8182). The server's own stamp
/// rides at the end of each tick sync, and a client sends this lane only to a server whose tick
/// syncs carry one: older peers ignore the trailing stamp and never see the lane (ADR-8889; wire
/// 6).
pub(crate) const LANE_CLOCK: u8 = 5;
/// A compressed game message, server to client on a reliable channel, to clients that accepted the
/// server's offer only (`crate::payload_compress`, ADR-16964).
pub(crate) const LANE_GAME_COMPRESSED: u8 = 6;
/// A client's answer to the offer behind a tick sync: `version u8`, once per connection, reliable
/// (ADR-16964). Only sent to a server that made the offer.
pub(crate) const LANE_COMPRESS_ACCEPT: u8 = 7;

/// Datagrams one `receive` call does real work for at most outside connected peers (handshakes,
/// rebinds, unknown sources), and the share connected peers split per receive (ADR-8181).
const MAX_DATAGRAMS_PER_RECEIVE: usize = 4096;
/// The message encode buffer the server keeps between sends is dropped past this size, so one
/// huge message does not pin its storage for the server's life (ADR-10081).
const ENCODE_SCRATCH_MAX_BYTES: usize = 64 * 1024;
/// Datagrams one `receive` call reads at most, so a flood cannot stall a frame. Above the work
/// budget: a datagram over its peer's rate or slice is dropped after a header parse and one lookup,
/// so reading past a flood is cheap and the other peers' datagrams behind it are reached (ADR-8181).
pub const MAX_DATAGRAMS_READ_PER_RECEIVE: usize = 4 * MAX_DATAGRAMS_PER_RECEIVE;
/// Datagrams one `receive` call reads at most from a socket that reads several per system call
/// ([`DatagramSocket::batches_receive`]; `recvmmsg` on Linux and Android): twice
/// [`MAX_DATAGRAMS_READ_PER_RECEIVE`]. A batched read costs about 0.56-0.68 us a datagram on the
/// test host against 0.95-1.01 us for single reads, so the wider read stays near the old read's time
/// (about 18 ms against 16 ms at the cap), and the datagrams of
/// other peers behind a flood of that size are reached in the same receive (KI-NT-020,
/// ADR-10562).
pub const MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE: usize = 2 * MAX_DATAGRAMS_READ_PER_RECEIVE;
/// Key exchanges (the curve work of a `KeyInit` or a resume) one `receive` call finishes at most.
/// A join burst arrives faster than one pass should do curve work for: the `KeyInit`s over this
/// count wait for the next `receive` instead of stretching this one.
pub const MAX_KEY_EXCHANGES_PER_RECEIVE: usize = 8;
/// `KeyInit`s waiting for a later `receive`'s key-exchange budget, at most: one second of the
/// server-wide handshake rate at its default. Past it a `KeyInit` is dropped and the client's
/// resend comes back.
pub const MAX_DEFERRED_KEY_INITS: usize = DEFAULT_HANDSHAKES_PER_S as usize;
/// Datagrams one batched read asks the socket for.
const RECV_BATCH: usize = 64;
/// The part of a receive's unattributed work budget (`MAX_DATAGRAMS_PER_RECEIVE`: handshakes,
/// rebinds, unknown sources) one source prefix (IPv4 /24, IPv6 /56) may take, so a flood from one
/// prefix leaves three quarters of it to the others (SP-48, ADR-10562).
pub const MAX_UNATTRIBUTED_PER_PREFIX: u32 = (MAX_DATAGRAMS_PER_RECEIVE / 4) as u32;
/// The least per-receive slice of a connected peer: [`MAX_DATAGRAMS_READ_PER_RECEIVE`]'s work
/// budget is split evenly between peers, but never below this many datagrams each (four full polls
/// of the default link).
pub const MIN_PEER_SLICE: u32 = 256;
/// Messages of one channel a peer may deliver per `receive`. Past it unreliable messages are
/// dropped (and the peer is over rate, ADR-8181), and a reliable one disconnects the peer with
/// `Flood`. The channels count apart: only the
/// reliable window, which keeps a correct peer far below this, makes the reliable count safe to act on.
pub const MAX_PEER_MESSAGES_PER_RECEIVE: u32 = 4096;
/// A connected peer whose malformed score reaches this many points is removed (`MalformedPacket`).
/// Each refused message adds its kind's weight ([`RejectKind::malformed_weight`]) and the score
/// leaks `inbound::MALFORMED_LEAK_PER_S` points a second; good or empty packets earn nothing
/// (ADR-8181), so garbage mixed with good traffic still adds up. Only traffic that authenticated
/// under the peer's session keys (or, on a plain link, came from its validated address) is scored
/// (ADR-8606). The replication runtime scores its own refusals (voice, ADR-7984) against the same
/// limit.
pub const MALFORMED_SCORE_LIMIT: u32 = 1024;
/// Malformed points of one refusal that only a broken or hostile sender produces (ADR-8606): an
/// authenticated message or packet that failed to decode, an unknown lane, an out-of-range field.
/// At the soak's 63 refusals a second the score passes [`MALFORMED_SCORE_LIMIT`] in about 1 s; a
/// drip of 5 a second in about 13.5 s; a peer below one such refusal every 4 s never climbs.
pub const MALFORMED_WEIGHT: u32 = 16;
/// Malformed points of a refusal that a correct client can still cause without a broken link or
/// codec (ADR-8606): a spectator's input, which is well formed, refused undecoded, and comes from a
/// host game that kept its input loop running for a spectator.
pub const MALFORMED_WEIGHT_MISUSE: u32 = 1;
/// Source IPs the handshake limiter tracks.
const MAX_HANDSHAKE_SOURCES: usize = 65_536;
/// Disconnect notices are sent this many times (they are not acknowledged).
const DISCONNECT_REPEATS: usize = 3;

/// A ban the abuse policy decided while removing a peer, applied once that removal is reported
/// (ADR-16173).
#[derive(Debug, Clone, Copy)]
struct AbuseBan {
    addr: SocketAddr,
    block: AddrBlock,
    reason: DisconnectReason,
    ban_s: u64,
}

/// A new join may replace the sealed peer at its address once that peer has been silent this
/// long, in milliseconds. Well above the keepalive, and below the client's connect timeout.
pub const SEALED_PEER_QUIET_MS: u64 = 2_000;

/// Server settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Player capacity: players and dormant holds. Spectators have slots of their own,
    /// [`Self::max_spectators`] (wire 7 N-27, ADR-11576).
    pub max_peers: usize,
    /// Authoritative tick rate.
    pub tick_rate_hz: u32,
    /// Required client build id; empty accepts any build.
    pub build: String,
    /// Host password; `None` for an open server.
    pub password: Option<String>,
    /// Flag thresholds and the silence timeout.
    pub health: HealthPolicy,
    /// Per-connection channel tuning.
    pub link: LinkConfig,
    /// Outbound network conditioner (off by default).
    pub conditioner: ConditionerConfig,
    /// Reliable messages per peer per second the server will send (`0` = unlimited).
    pub reliable_msgs_per_s: u32,
    /// Future ticks of input buffered per peer.
    pub input_buffer_ticks: usize,
    /// How often each client gets a tick sync, in milliseconds.
    pub tick_sync_interval_ms: u64,
    /// Peers one address block may hold at once (`0` = no limit): one IPv4 address, or one IPv6
    /// /64 (ADR-3283). Keeps one machine or subscriber from taking every slot; raise it for
    /// players behind one carrier-grade NAT. With `resume_grace_ms` above 0, a player that leaves
    /// holding its resume ticket (a goodbye, or a timeout into dormancy) keeps its slot of the
    /// block for the grace, and its return with the ticket is never counted as a new peer; a fresh
    /// join counts the held slots too and may borrow at most one, so a block holds at most this
    /// many plus one through joins (ADR-8733).
    pub max_peers_per_ip: usize,
    /// When links are encrypted. The default requires it for every non-loopback peer (ADR-1901).
    pub crypto: CryptoMode,
    /// The server's static key; `None` derives one from the server's secret, so it changes every
    /// run unless the caller keeps it. Clients pin the public half.
    #[serde(skip)]
    pub identity: Option<ServerIdentity>,
    /// Key exchanges one second may run (`0` = no limit). Each costs a few curve operations.
    pub max_handshakes_per_s: u32,
    /// Proved handshake packets one address block (an IPv4 address or an IPv6 /64) may send per
    /// second (`0` = no limit), with a burst of twice that. Only packets that brought a valid
    /// cookie back (`ChallengeResponse`, `KeyInit`) are counted, after their keyed cookie check
    /// (one short BLAKE3), so a forged source address cannot spend a real client's allowance
    /// (ADR-3283); no join validation or curve work runs for a packet over it. A `ConnectRequest`
    /// is never counted: its source is unproved, and its answer is no larger than it.
    pub handshakes_per_ip_per_s: u32,
    /// Handshake answers (a `Challenge` or `Deny`) one second may send in reply to pre-proof
    /// `ConnectRequest`s, unusable-cookie refreshes and version probes, server-wide (`0` = no
    /// limit; default 4,096, spec 120 § 11.4). A request over the cap is dropped without an
    /// answer, so a spoofed-address flood cannot turn the server into a 1:1 packet reflector
    /// (ADR-4936). Within the cap each source prefix (IPv4 /24, IPv6 /56) gets a fair share of the
    /// rate among the prefixes asking, and an answer whose cookie comes back valid is given back
    /// to its prefix (ADR-8718): a forged flood from many prefixes spends only their shares, and a
    /// forger can spend a real client's share only by forging that client's own prefix (finding
    /// 23, ADR-3283). Banned sources are still refused, after their cookie proves the address, in
    /// `on_key_init` and the join admission.
    pub pre_proof_answers_per_s: u32,
    /// When the server moves each peer's sending key on (ADR-2416). Each client's records are
    /// followed whatever this says.
    pub rekey: RekeyPolicy,
    /// How long a player that timed out stays dormant, in milliseconds (spec 120 § 10.3, ADR-8298):
    /// its `PeerId` and slot are held and a join that presents its resume ticket comes back as the
    /// same peer ([`ServerEvent::PeerDormant`], [`ServerEvent::PeerResumed`]). `0` (the default)
    /// keeps no dormant peers: a timeout is a [`ServerEvent::PeerLeft`] at once. `NetLink` turns
    /// it on (`link::LinkOptions::resume_grace_ms`).
    pub resume_grace_ms: u64,
    /// One uplink shared by every peer (spec 120 § 4.2 item 8, ADR-8301): an aggregate rate
    /// controller fed by the peers' delivery rates and the host's own queueing signal, split with
    /// weighted max-min fairness (spectators a quarter). [`ServerConfig::listen_server`] turns it
    /// on; a dedicated server may set it with [`Self::uplink_bytes_per_second`].
    #[serde(default)]
    pub shared_uplink: bool,
    /// The shared uplink's fixed capacity, bytes per second (`server_rate_bytes`); 0 measures it.
    #[serde(default)]
    pub uplink_bytes_per_second: u32,
    /// Bytes of out-of-order reliable fragments all peers together may make the server store
    /// (spec 120 § 5.2, ADR-7981); `0` (the default) means
    /// `min(64 MiB, 32 KiB x max_peers)` ([`ServerConfig::reassembly_budget_bytes`]). A packet that
    /// would store past it is refused as if lost; each peer's own cap is
    /// `LinkConfig::connection_buffer_bytes`.
    pub server_buffer_bytes: usize,
    /// Per-peer inbound rate policy (spec 120 § 11.3, ADR-8181): packet, byte and message buckets
    /// charged before the AEAD open, and removal with `DisconnectReason::Flood` after two seconds
    /// over them. The default derives the rates from `tick_rate_hz` and `link`.
    pub inbound: InboundRateConfig,
    /// Spectator slots, apart from the players' [`Self::max_peers`] (wire 7 N-27, ADR-11576):
    /// a spectator never takes a player's slot nor a player a spectator's. `0` refuses every
    /// spectator join (`full`, detail [`crate::spectator::SPECTATOR_FULL_DETAIL`]). Default
    /// [`crate::spectator::DEFAULT_MAX_SPECTATORS`].
    pub max_spectators: usize,
    /// Server ticks every game message for a spectator is held before it reaches the transport
    /// (anti-ghosting, wire 7 N-27, ADR-11576); its tick syncs carry the tick minus the delay
    /// and its accept's class says it (`ConnectionClass::Spectator { delay_ticks }`). `0` (the
    /// default) holds nothing. The ECS bridge's frames, plain sends, broadcasts and the lockstep
    /// spectator feed are all held; handshake, keepalive and disconnect packets are not.
    pub spectator_delay_ticks: u16,
    /// Per-source backoff after wrong host passwords (ADR-14597): after
    /// [`PasswordBackoff::failures_before_delay`] wrong proofs from one address block (an IPv4
    /// address or an IPv6 /64) its next join waits, doubling per further wrong proof up to a cap.
    /// Checked after the handshake cookie proves the address and before any key work; a waiting
    /// block's handshake is dropped unanswered, so the client's own resends carry it past the
    /// wait. Relay addresses are exempt, as from the other per-address limits. Every wrong proof
    /// is reported as [`ServerEvent::PasswordRefused`]. Only consulted while a password is set.
    pub password_backoff: PasswordBackoff,
    /// Repeat-offender escalation (ADR-16173): every removal of a sealed peer for
    /// [`DisconnectReason::Flood`], [`DisconnectReason::MalformedPacket`] or
    /// [`DisconnectReason::ProtocolError`] is a strike against its address block (an IPv4
    /// address, an IPv6 /64, or one platform peer); [`AbusePolicy::strikes_before_ban`] strikes
    /// within [`AbusePolicy::window_ms`] ban the block for [`AbusePolicy::ban_s`] seconds, doubling
    /// per further ban, and raise [`ServerEvent::AbuseBanned`]. Relay addresses are never struck.
    /// [`AbusePolicy::off`] keeps the counting and drops the bans.
    pub abuse: AbusePolicy,
    /// Further client build ids admitted besides [`Self::build`] (ADR-16185): hotfix builds that
    /// change neither the wire nor the replicated schema, so an older client may keep playing. Only
    /// consulted when `build` is set; a build not listed is refused with `build_mismatch`.
    #[serde(default)]
    pub compatible_builds: Vec<String>,
    /// The most all peers together may send per flush window (ADR-16964), so a large match's
    /// fan-out does not overrun the kernel's send buffer. Off by default. What does not fit is
    /// carried over in a fixed order, never dropped ([`FlushBudget`]).
    #[serde(default)]
    pub flush_budget: FlushBudget,
    /// Compression of the large reliable messages the game marks with
    /// [`NetGame::compress_payload`] (ADR-16964). Off by default: nothing is offered to clients and
    /// the wire is unchanged.
    #[serde(default)]
    pub payload_compression: PayloadCompression,
}

/// Most of [`ServerConfig::reassembly_budget_bytes`] when it is derived: 64 MiB.
pub const MAX_SERVER_BUFFER_BYTES: usize = 64 * 1024 * 1024;
/// Derived [`ServerConfig::reassembly_budget_bytes`] per peer slot: 32 KiB.
pub const SERVER_BUFFER_BYTES_PER_PEER: usize = 32 * 1024;

impl ServerConfig {
    /// The defaults of a listen server: the host's home uplink is shared by every client, so the
    /// shared uplink is on (spec 120 § 4.2 item 8).
    pub fn listen_server() -> Self {
        Self {
            shared_uplink: true,
            ..Self::default()
        }
    }

    /// The server-wide reassembly budget in force: `server_buffer_bytes`, or
    /// `min(64 MiB, 32 KiB x max_peers)` when that is `0`.
    pub fn reassembly_budget_bytes(&self) -> usize {
        if self.server_buffer_bytes > 0 {
            self.server_buffer_bytes
        } else {
            MAX_SERVER_BUFFER_BYTES.min(SERVER_BUFFER_BYTES_PER_PEER.saturating_mul(self.max_peers.max(1)))
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_peers: 16,
            tick_rate_hz: 30,
            build: String::new(),
            password: None,
            health: HealthPolicy::default(),
            link: LinkConfig::default(),
            conditioner: ConditionerConfig::default(),
            reliable_msgs_per_s: 0,
            input_buffer_ticks: 64,
            tick_sync_interval_ms: 250,
            max_peers_per_ip: 8,
            crypto: CryptoMode::default(),
            identity: None,
            max_handshakes_per_s: DEFAULT_HANDSHAKES_PER_S,
            handshakes_per_ip_per_s: 64,
            pre_proof_answers_per_s: 4_096,
            rekey: RekeyPolicy::default(),
            resume_grace_ms: 0,
            shared_uplink: false,
            uplink_bytes_per_second: 0,
            server_buffer_bytes: 0,
            inbound: InboundRateConfig::default(),
            max_spectators: crate::spectator::DEFAULT_MAX_SPECTATORS,
            spectator_delay_ticks: 0,
            password_backoff: PasswordBackoff::default(),
            abuse: AbusePolicy::default(),
            compatible_builds: Vec::new(),
            flush_budget: FlushBudget::default(),
            payload_compression: PayloadCompression::default(),
        }
    }
}

/// Why [`NetServer::adopt_dormant`] refused (spec 120 § 10.5, ADR-8901). [`Self::code`] is the
/// agent-protocol code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptError {
    /// The server keeps no dormant peers ([`ServerConfig::resume_grace_ms`] is 0).
    ResumeOff,
    /// The ticket is all zeros (the wire's "no ticket").
    ZeroTicket,
    /// The id is the server's own (`PeerId::SERVER`).
    ServerId,
    /// The id is connected, dormant or kept already.
    IdInUse,
    /// Another peer of this server holds the same ticket.
    TicketInUse,
    /// The server was shut down.
    Closed,
}

impl AdoptError {
    /// Lowercase code (agent protocol, logs).
    pub fn code(self) -> &'static str {
        match self {
            Self::ResumeOff => "adopt_resume_off",
            Self::ZeroTicket => "adopt_zero_ticket",
            Self::ServerId => "adopt_server_id",
            Self::IdInUse => "adopt_id_in_use",
            Self::TicketInUse => "adopt_ticket_in_use",
            Self::Closed => "adopt_closed",
        }
    }
}

impl std::fmt::Display for AdoptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for AdoptError {}

/// Something that happened on the server.
#[derive(Debug, Clone)]
pub enum ServerEvent<G: NetGame> {
    /// A peer became silent; its seat and connection are retained.
    PeerInterrupted {
        /// The silent peer.
        peer: PeerId,
    },
    /// Authentic traffic returned after an interruption.
    PeerRestored {
        /// The restored peer.
        peer: PeerId,
    },
    /// A peer joined.
    PeerJoined {
        /// Its id.
        peer: PeerId,
        /// Its display name.
        name: String,
        /// Player or spectator.
        role: PeerRole,
        /// The game's join data.
        join: G::JoinData,
    },
    /// A player timed out and is dormant (spec 120 § 10.3; only with
    /// [`ServerConfig::resume_grace_ms`] above 0): its connection is gone, but its `PeerId` and
    /// slot are held for the grace window. [`ServerEvent::PeerResumed`] follows when it comes back
    /// with its ticket, or [`ServerEvent::PeerLeft`] (`timeout`) when the grace ends.
    PeerDormant {
        /// The dormant peer.
        peer: PeerId,
        /// Why its connection ended (`timeout`).
        reason: DisconnectReason,
    },
    /// A peer came back with its resume ticket on a new connection and keeps its `PeerId`
    /// (spec 120 § 10.3): from dormancy, or taking over a connection the server still held (the
    /// old one is dropped without an event).
    PeerResumed {
        /// Its id, the same as before.
        peer: PeerId,
        /// Its display name.
        name: String,
        /// Player or spectator.
        role: PeerRole,
        /// The game's join data.
        join: G::JoinData,
    },
    /// A peer left or was removed.
    PeerLeft {
        /// Its id.
        peer: PeerId,
        /// Why.
        reason: DisconnectReason,
    },
    /// A game message arrived.
    Message {
        /// From whom.
        peer: PeerId,
        /// On which channel.
        channel: Channel,
        /// The message.
        message: G::Message,
    },
    /// The server refused one message a connected peer sent (spec 70 § 6.7, ADR-7892). Nothing in
    /// it reached the game or the tick driver. When `kind` is fatal
    /// ([`RejectKind::is_fatal`]) the server has already removed the peer, and a
    /// [`ServerEvent::PeerLeft`] with [`DisconnectReason::ProtocolError`] follows
    /// ([`DisconnectReason::Flood`] for [`RejectKind::Flood`]); otherwise the
    /// message scored malformed points, and a peer whose points pass the limit leaves with
    /// [`DisconnectReason::MalformedPacket`]. A host may act on it itself, for example
    /// [`NetServer::kick`] a peer on its first rejection.
    Rejected {
        /// The sender.
        peer: PeerId,
        /// What was refused.
        kind: RejectKind,
        /// The decode error.
        error: WireError,
    },
    /// A peer's connection grade changed (spec 120 § 13.1, ADR-8182): with hysteresis, at most
    /// one change per [`crate::quality::DEGRADE_HOLD_MS`], and `Interrupted` once per outage.
    /// [`NetServer::peer_quality`] has the signals behind it.
    QualityChanged {
        /// The peer.
        peer: PeerId,
        /// The grade shown before.
        from: LinkGrade,
        /// The grade shown now.
        to: LinkGrade,
    },
    /// A join brought a verified wrong password (ADR-14597): its handshake cookie proved the
    /// address, and its proof did not match. Carries no password or proof bytes.
    PasswordRefused {
        /// The address the join came from.
        addr: SocketAddr,
        /// Its address block, which the backoff counts by (an IPv4 address or an IPv6 /64).
        block: AddrBlock,
        /// Wrong passwords this block has sent while remembered, this one included; `0` for a
        /// relay address, which the backoff does not count.
        attempts: u32,
        /// How long the block now waits before its next join is checked, milliseconds (`0`:
        /// none).
        retry_after_ms: u64,
    },
    /// The abuse policy ([`ServerConfig::abuse`], ADR-16173) banned an address block whose peers
    /// were removed for abuse too often. [`NetServer::unban_ip`] lifts the ban;
    /// [`NetServer::abuse_bans`] lists those in force. Any other peer still connected from the
    /// block is removed with [`DisconnectReason::Banned`]; its `PeerLeft` follows this event.
    AbuseBanned {
        /// The address of the peer whose removal earned the ban.
        addr: SocketAddr,
        /// The banned block (an IPv4 address, an IPv6 /64, or one platform peer).
        block: AddrBlock,
        /// Why that peer was removed.
        reason: DisconnectReason,
        /// How long the ban lasts, seconds.
        ban_s: u64,
    },
}

/// What [`ServerEvent::Rejected`] (or the replication runtime's `NetRejection`) refused
/// (ADR-7892, ADR-7984; spec 120 § 11.2). New kinds are added as the hostile-input policy grows, so
/// a match on it needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RejectKind {
    /// An input bundle whose decode reported a field over its cap ([`WireError::TooLong`]): a
    /// bundle of more than [`crate::tick::MAX_BUNDLE_INPUTS`] inputs, or a field of the game's input
    /// codec (a command tail, say) longer than the codec allows. A correct client never sends it,
    /// so it is a protocol violation: the sender is disconnected at once with
    /// [`DisconnectReason::ProtocolError`], the way the connection layer treats an over-long
    /// field. Other peers are not affected.
    InputTooLong,
    /// An input bundle that failed to decode otherwise: truncated, a value the game's codec
    /// refuses, or bytes left over after the bundle. Scores [`MALFORMED_WEIGHT`] malformed points.
    InputMalformed,
    /// A game message that failed to decode, or left bytes over. Scores [`MALFORMED_WEIGHT`]
    /// malformed points.
    MessageMalformed,
    /// A message on a lane the server does not know, or with no lane byte. Scores
    /// [`MALFORMED_WEIGHT`] malformed points.
    UnknownLane,
    /// A reliable message reassembled past `LinkConfig::max_reliable_message_bytes`. Fatal.
    ReliableTooLong,
    /// More reliable messages waited than the connection holds. Fatal.
    InboxFull,
    /// A reliable fragment longer than one packet of the link's configuration carries. Fatal
    /// (spec 120 § 5.2, ADR-7981).
    FragmentTooLong,
    /// The peer made the server store more out-of-order fragments than its connection's cap.
    /// Fatal (spec 120 § 5.2, ADR-7981).
    ReassemblyOverCap,
    /// The peer left a reliable message unfinished, or a gap before stored fragments unfilled,
    /// for `max(4 x RTO, 2 s)` while it kept sending. Fatal (spec 120 § 5.2, ADR-7981).
    ReassemblyStalled,
    /// The peer stayed over its inbound packet, byte or message rate for
    /// `InboundRateConfig::flood_disconnect_ms`, or sent more reliable messages in one receive than
    /// [`MAX_PEER_MESSAGES_PER_RECEIVE`]. Fatal; the [`ServerEvent::PeerLeft`] that follows has
    /// [`DisconnectReason::Flood`] (spec 120 § 11.3, ADR-8181).
    Flood,
    /// An input (bundle or reliable input) from a spectator, who has no seat to drive. Refused
    /// undecoded; scores [`MALFORMED_WEIGHT_MISUSE`] malformed point (ADR-7984, ADR-8606).
    SpectatorInput,
    /// A voice packet that did not parse (it spent a token of the sender's voice rate bucket
    /// first), or a voice control message with an unknown kind or an over-long block account
    /// (ADR-8438). Raised by the replication runtime for the voice relay; scores
    /// [`MALFORMED_WEIGHT`] malformed points (ADR-7984, ADR-8606).
    VoiceMalformed,
    /// A message type only the server may send (`ToOwner`, `Broadcast`) arrived from a client.
    /// Raised by the replication runtime. A correct client never sends one, so it is fatal: the
    /// sender is disconnected with [`DisconnectReason::ProtocolError`] (ADR-7984).
    ServerOnlyMessage,
    /// The peer stored more out-of-order fragments on one stream than that stream's window, past
    /// the flow-control credit it was given. Fatal (spec 120 § 5.2, ADR-8302).
    StreamOverCap,
    /// The peer sent on a reliable stream the table does not declare. Fatal (ADR-8302).
    UnknownStream,
}

impl From<LinkFailure> for RejectKind {
    fn from(failure: LinkFailure) -> Self {
        match failure {
            LinkFailure::MessageTooLong => Self::ReliableTooLong,
            LinkFailure::InboxFull => Self::InboxFull,
            LinkFailure::FragmentTooLong => Self::FragmentTooLong,
            LinkFailure::ReassemblyOverCap => Self::ReassemblyOverCap,
            LinkFailure::ReassemblyStalled => Self::ReassemblyStalled,
            LinkFailure::StreamOverCap => Self::StreamOverCap,
            LinkFailure::UnknownStream => Self::UnknownStream,
        }
    }
}

impl RejectKind {
    /// Stable lowercase name (`input_too_long`, `input_malformed`, `message_malformed`,
    /// `unknown_lane`, `reliable_too_long`, `inbox_full`, `fragment_too_long`,
    /// `reassembly_over_cap`, `reassembly_stalled`, `flood`, `spectator_input`, `voice_malformed`,
    /// `server_only_message`, `stream_over_cap`, `unknown_stream`), for logs and the agent
    /// protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputTooLong => "input_too_long",
            Self::InputMalformed => "input_malformed",
            Self::MessageMalformed => "message_malformed",
            Self::UnknownLane => "unknown_lane",
            Self::ReliableTooLong => "reliable_too_long",
            Self::InboxFull => "inbox_full",
            Self::FragmentTooLong => "fragment_too_long",
            Self::ReassemblyOverCap => "reassembly_over_cap",
            Self::ReassemblyStalled => "reassembly_stalled",
            Self::Flood => "flood",
            Self::SpectatorInput => "spectator_input",
            Self::VoiceMalformed => "voice_malformed",
            Self::ServerOnlyMessage => "server_only_message",
            Self::StreamOverCap => "stream_over_cap",
            Self::UnknownStream => "unknown_stream",
        }
    }

    /// Every kind, in declaration order (for docs, tests and agent tables).
    pub const ALL: [RejectKind; 7] = [
        Self::InputTooLong,
        Self::InputMalformed,
        Self::MessageMalformed,
        Self::UnknownLane,
        Self::SpectatorInput,
        Self::VoiceMalformed,
        Self::ServerOnlyMessage,
    ];

    /// Malformed points one rejection of this kind scores (ADR-8606): [`MALFORMED_WEIGHT`] for an
    /// authenticated message that failed to decode or named an unknown lane
    /// (`InputMalformed`, `MessageMalformed`, `UnknownLane`, `VoiceMalformed`: no lossy, reordering
    /// or migrating link produces one, because a damaged datagram fails its tag and a late or
    /// duplicated one is dropped before decode), [`MALFORMED_WEIGHT_MISUSE`] for `SpectatorInput`,
    /// and 0 for the fatal kinds, which remove the peer instead of scoring. This is the weight of
    /// the server's transport score; the replication runtime's own voice score (ADR-7984) still
    /// charges one point per refusal against its pass credit.
    pub fn malformed_weight(self) -> u32 {
        match self {
            Self::InputMalformed | Self::MessageMalformed | Self::UnknownLane | Self::VoiceMalformed => {
                MALFORMED_WEIGHT
            }
            Self::SpectatorInput => MALFORMED_WEIGHT_MISUSE,
            _ => 0,
        }
    }

    /// True when the rejection disconnects the sender at once.
    pub fn is_fatal(self) -> bool {
        !matches!(
            self,
            Self::InputMalformed
                | Self::MessageMalformed
                | Self::UnknownLane
                | Self::SpectatorInput
                | Self::VoiceMalformed
        )
    }
}

/// What opening a sealed record under a connected peer's keys gave (ADR-8666).
#[derive(Debug)]
enum Opened {
    /// It authenticated and names a kind.
    Record(SealedKind, Vec<u8>),
    /// It authenticated, but its kind byte names no kind: already counted and scored.
    UnknownKind,
    /// It failed its open (forged, replayed, damaged): counted, charged to no one.
    Failed,
}

/// How a join reached the admission checks.
#[derive(Debug)]
enum JoinPath {
    /// A plain link's `ChallengeResponse`.
    Plain,
    /// The sealed `Join` of the pending handshake at the join's address.
    Sealed,
    /// The key confirmation of a pending one-round-trip resume (ADR-8858 A1, ADR-8902). Its
    /// accept is with the client already, so nothing is minted and no accept is sent, and a
    /// refusal is a sealed `Disconnect` on the pending link.
    Resume(Box<PendingResume>),
}

#[derive(Debug)]
struct PeerConn {
    presentation_capable: bool,
    presentation_offer: Option<u32>,
    conn: Connection,
    token: u32,
    client_nonce: u64,
    last_sync_ms: Option<u64>,
    last_sync_tick: Option<u64>,
    /// Consecutive tick-sync intervals where the server ticked slower than nominal
    /// (`CLOCK_RATE_SLOW_THRESHOLD`); once `>= 2`, triggers one early recovery sync when nominal
    /// ticks resume (ADR-16869).
    slow_syncs: u8,
    /// Queued tick sync `(essential_id, sync_tick)` not yet packed.
    pending_sync: Option<(u64, u64)>,
    inputs_too_far_ahead: u64,
    /// This player's input arrivals for its [`LinkFeedback`] (ADR-8077).
    arrivals: InputArrivals,
    /// The feedback queued and not yet packed.
    pending_feedback: Option<u64>,
    /// The last feedback this peer was sent, for `net.peers`.
    last_feedback: Option<LinkFeedback>,
    /// This peer's connection quality (ADR-8182).
    quality: QualityTracker,
    link: Option<Box<SecureLink>>,
    /// Unreliable messages delivered since the current `receive` began.
    unreliable: u32,
    /// Reliable messages delivered since the current `receive` began.
    reliable: u32,
    /// An `Accept` was sent again for a resent `Join` in the current `receive` (ADR-8734): one
    /// answer per receive is all a lost accept needs.
    accept_resent: bool,
    /// Rate buckets, flood timer and malformed score (ADR-8181).
    inbound: PeerInbound,
    /// Candidate addresses of an address change, waiting for path validation (ADR-8299).
    path: PathState,
    /// A spectator's delay queue (wire 7 N-27, ADR-11576); `None` for a player, or with
    /// [`ServerConfig::spectator_delay_ticks`] at 0.
    delay: Option<Box<crate::spectator::SpectatorDelay>>,
    /// Validated moves to a new address.
    rebinds: u64,
    /// Records from a new address that were not let in (budget, ban, stale, key).
    rebinds_refused: u64,
    /// The resume ticket this connection's accept carried (spec 120 § 10.3).
    ticket: [u8; RESUME_TICKET_BYTES],
    /// The resumption ticket this connection's accept carried (wire 6, ADR-8858): kept so a
    /// resent accept carries the same one. `None` on a plain link.
    resumption: Option<[u8; RESUMPTION_TICKET_BYTES]>,
    /// The peer's resume epochs (ADR-8858 A2): they travel with the peer through dormancy and
    /// takeover.
    epochs: ResumeEpochs,
    /// The epoch of `resumption`, confirmed by this connection's first authenticated packet
    /// (0: no ticket was minted).
    accept_epoch: u32,
    /// Store-ticket bytes the hook accepted, so leave and a late refusal can end that store
    /// session. Not the resume `ticket` above: that one is minted by this server.
    store_ticket: Option<Vec<u8>>,
    /// Every older ticket of this peer the client may still hold, until it proves it holds this
    /// connection's accept (its first authenticated payload, ADR-8535). Until then the accept, and
    /// the new ticket in it, can be lost, or heard while an earlier attempt's datagram still
    /// carries an older ticket, so a retry with any of them resumes the same peer instead of
    /// joining as a new one. Bounded in number and time (ADR-8623).
    retry_tickets: UnconfirmedTokens,
    /// The client accepted the compression offer: it decodes [`LANE_GAME_COMPRESSED`].
    accepts_compressed: bool,
    /// What the compression stage did with this peer's messages (`net.peers`).
    compression: PayloadCompressionStats,
}

/// A game message as the compression stage left it.
#[derive(Clone)]
enum Packed {
    /// The stage does not apply to it: sent as it is, not counted.
    Skipped,
    /// Compressing did not make it smaller: sent as it is.
    Raw,
    /// The [`LANE_GAME_COMPRESSED`] frame.
    Smaller(Vec<u8>),
}

/// A player whose connection timed out, held for a resume (spec 120 § 10.3).
#[derive(Debug, Clone)]
struct Dormant {
    ticket: [u8; RESUME_TICKET_BYTES],
    /// The address the player timed out on: its block keeps the player's per-address slot for
    /// the grace (ADR-8733).
    ip: Option<IpAddr>,
    /// The store session the player held, kept open for the resume and ended with the hold.
    store_ticket: Option<Vec<u8>>,
    /// The timed-out connection's `PeerConn::retry_tickets`: its client never confirmed the
    /// accept, so it may still hold any of these older tickets (ADR-8535, ADR-8623).
    retry_tickets: UnconfirmedTokens,
    /// The timed-out connection's resume epochs (ADR-8858 A2).
    epochs: ResumeEpochs,
    /// The server clock at which the grace ends.
    until_ms: u64,
    /// The connection grade last shown for the player (`Interrupted` after the silence that
    /// timed it out): a resume shows the change back to the new connection's grade (ADR-8889).
    grade: LinkGrade,
    /// The role the hold is for (N-27, ADR-11576): the resume comes back in it, whatever role its
    /// join asks for, so a spectator's ticket never buys a seat.
    role: PeerRole,
}

/// Trial opens one candidate address may cost per peer per second: each is one AEAD attempt.
/// Counted per (peer, address) since ADR-8299, so forgeries from elsewhere cannot spend the budget
/// of the address the peer really moved to.
pub const REBIND_ATTEMPTS_PER_S: u32 = 8;
/// Before ADR-8299 a peer's address changed at most once in this long. Path validation replaced
/// the interval (a move needs the far end to answer a probe on the new path, so copied records
/// cannot make the traffic flap), and nothing reads it any more; it stays for source compatibility.
pub const REBIND_MIN_INTERVAL_MS: u64 = 1_000;

/// Join answers the admitted-nonce set remembers at most; past it the oldest row is evicted first.
const MAX_ADMITTED_NONCES: usize = 4_096;

/// Row counts of a [`NetServer`]'s per-connection tables ([`NetServer::table_sizes`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportTables {
    /// Connections (live peers).
    pub conns: usize,
    /// Session peers, reserved slots of dormant players included.
    pub session_peers: usize,
    /// Peers the tick driver buffers input for.
    pub tick_peers: usize,
    /// Session token to peer index.
    pub tokens: usize,
    /// Handshakes in progress.
    pub handshakes: usize,
    /// Peers with inputs held past the input buffer.
    pub early_inputs: usize,
    /// Reliable send rate buckets.
    pub send_governors: usize,
    /// Dormant players held for a resume.
    pub dormant: usize,
    /// Held slots claimed by a join and not confirmed yet.
    pub hold_claims: usize,
    /// Per-address slots held for players that left holding a ticket (bounded by their window).
    pub address_holds: usize,
    /// One-round-trip resumes answered and not confirmed yet.
    pub resumes: usize,
    /// Admitted join answers remembered until their cookie window closes.
    pub admitted_nonces: usize,
    /// Address blocks with wrong-password counts.
    pub password_backoff: usize,
    /// Transport events not polled yet.
    pub events: usize,
    /// Out-of-order reliable fragment bytes stored across every peer.
    pub reassembly_bytes: usize,
}

/// Join answers that made a peer, by canonical IP and client nonce, for as long as the cookie they
/// carried could still verify (two cookie buckets after admission). The cookie and the password
/// nonce bind the IP but not the port (ADR-7946), so without this a captured plain join answer
/// replayed from another port of the same IP inside the window would make a second peer.
/// Bounded: at most `MAX_ADMITTED_NONCES` rows, oldest evicted first; rows are pushed with
/// a monotonic expiry, so expired rows leave from the front.
#[derive(Debug, Default)]
struct AdmittedNonces {
    /// `(expires_ms, canonical IP, client nonce, address admitted from)`, oldest first.
    rows: VecDeque<(u64, IpAddr, u64, SocketAddr)>,
}

impl AdmittedNonces {
    /// Rows remembered.
    fn len(&self) -> usize {
        self.rows.len()
    }

    /// Forgets rows whose cookie window closed.
    fn expire(&mut self, now_ms: u64) {
        while self.rows.front().is_some_and(|row| row.0 <= now_ms) {
            self.rows.pop_front();
        }
    }

    /// True when the answer with `nonce` from `from`'s IP already made a peer from another address
    /// and its cookie may still verify: a replay, not a new client.
    fn admitted_elsewhere(&mut self, from: SocketAddr, nonce: u64, now_ms: u64) -> bool {
        self.expire(now_ms);
        let ip = from.ip().to_canonical();
        self.rows
            .iter()
            .any(|&(_, row_ip, row_nonce, addr)| row_ip == ip && row_nonce == nonce && addr != from)
    }

    /// True when the answer with `nonce` already made a peer from `from` itself. Reached only
    /// after the "our accept was lost, answer again" check, so the peer it made no longer holds
    /// `from` with that nonce (a later attempt took it over, or it moved or went dormant): a
    /// datagram of that attempt still in flight, not a new client (ADR-8623). A live client whose
    /// answer this was starts a fresh attempt with a new nonce.
    fn admitted_here(&mut self, from: SocketAddr, nonce: u64, now_ms: u64) -> bool {
        self.expire(now_ms);
        self.rows
            .iter()
            .any(|&(_, _, row_nonce, addr)| row_nonce == nonce && addr == from)
    }

    /// Remembers an admitted answer until every cookie it could carry has expired.
    fn insert(&mut self, from: SocketAddr, nonce: u64, now_ms: u64) {
        self.expire(now_ms);
        if self.rows.len() >= MAX_ADMITTED_NONCES {
            self.rows.pop_front();
        }
        let expires_ms = now_ms.saturating_add(2 * crate::handshake::COOKIE_BUCKET_MS);
        self.rows
            .push_back((expires_ms, from.ip().to_canonical(), nonce, from));
    }
}

/// The connection send a held message of `class` goes to: `Some(channel)` for `send`, `None` for
/// `send_essential` ([`crate::connection::Connection::admits`]).
fn held_channel(class: crate::spectator::HeldClass) -> Option<Channel> {
    match class {
        crate::spectator::HeldClass::Channel(channel) => Some(channel),
        crate::spectator::HeldClass::Essential => None,
    }
}

/// Holds a spectator's game message for `delay_ticks` (wire 7 N-27, ADR-11576). A message the
/// spectator's link could never take is refused now, as a player's send is (`TooLarge`,
/// `UnknownStream`), not admitted and dropped at its tick.
fn hold_for_spectator(
    pc: &mut PeerConn,
    totals: &mut SpectatorTotals,
    tick: u64,
    delay_ticks: u16,
    class: crate::spectator::HeldClass,
    bytes: Vec<u8>,
) -> Result<(), SendError> {
    pc.conn
        .admits(held_channel(class), bytes.len(), pc.header_bytes(), false)?;
    let Some(delay) = pc.delay.as_mut() else {
        return Err(SendError::NotConnected);
    };
    let shed = delay.shed;
    let refused = delay.refused;
    let result = delay.hold(tick.saturating_add(u64::from(delay_ticks)), class, bytes);
    totals.shed += delay.shed - shed;
    totals.refused += delay.refused - refused;
    result
}

/// Hands a spectator's held messages that are due at `tick` to its transport, oldest first,
/// while its send queues take them. The first one a full queue refuses (`Backpressure`) stops the
/// pass and stays at the front of the hold for the next flush, with everything after it: nothing
/// admitted is dropped for a burst that comes due at once. Only a message the link now refuses for
/// good (a size limit that shrank under it, PMTU) is shed.
fn release_held(pc: &mut PeerConn, tick: u64, totals: &mut SpectatorTotals) {
    let header_bytes = pc.header_bytes();
    let Some(delay) = pc.delay.as_mut() else {
        return;
    };
    if delay.peek_due(tick).is_none() {
        return;
    }
    let _span = tracing::trace_span!("regia_net::spectator_release", held = delay.len()).entered();
    while let Some(next) = delay.peek_due(tick) {
        let channel = held_channel(next.class);
        match pc.conn.admits(channel, next.bytes.len(), header_bytes, true) {
            Ok(()) => {}
            Err(SendError::Backpressure(_)) => break,
            Err(_) => {
                delay.shed_front();
                totals.shed += 1;
                continue;
            }
        }
        let Some(held) = delay.pop_due(tick) else {
            break;
        };
        let sent = match channel {
            Some(channel) => pc.conn.send(channel, held.bytes, header_bytes),
            None => pc.conn.send_essential(held.bytes, header_bytes),
        };
        match sent {
            Ok(()) => totals.released += 1,
            Err(_) => totals.shed += 1,
        }
    }
}

/// Server-wide spectator counters (wire 7 N-27, ADR-11576).
#[derive(Debug, Clone, Copy, Default)]
struct SpectatorTotals {
    refused_full: u64,
    released: u64,
    shed: u64,
    refused: u64,
}

impl PeerConn {
    fn header_bytes(&self) -> usize {
        if self.link.is_some() {
            SEALED_RESERVED_HEADER_BYTES
        } else {
            CONNECTED_HEADER_BYTES
        }
    }
}

/// The authoritative server. See the module docs.
pub struct NetServer<G: NetGame, S: DatagramSocket> {
    socket: S,
    config: ServerConfig,
    /// Spectator counters for `net.status` (wire 7 N-27, ADR-11576).
    spectators: SpectatorTotals,
    /// The tick the spectator delay counts in when the application steps its own (a lockstep
    /// host, [`NetServer::set_spectator_tick`]); `None`: the tick driver's.
    spectator_tick: Option<u64>,
    /// Relay IPs (spec 120 § 10.6): every client relayed by one relay shares its IP, each on its
    /// own allocation port, so the per-IP caps count these by address instead.
    relay_ips: Vec<std::net::IpAddr>,
    /// Key exchanges done in the current `receive` (at most [`MAX_KEY_EXCHANGES_PER_RECEIVE`]
    /// for `KeyInit`s).
    key_exchanges_this_receive: usize,
    /// `KeyInit`s over this receive's key-exchange budget, with their source, handled first in
    /// the next `receive` (at most [`MAX_DEFERRED_KEY_INITS`], one per source).
    deferred_key_inits: VecDeque<(Vec<u8>, SocketAddr)>,
    protocol_id: u64,
    /// The run-time content hash clients must match ([`NetServer::set_content_hash`]); `None`
    /// checks no content beyond the protocol id.
    runtime_content: Option<u64>,
    /// Answers the plaintext version probe on this socket (spec 120 § 12.2, ADR-7985).
    probe: ProbeResponder,
    /// The last join refused for `protocol_mismatch`, from the refused client's side.
    version_mismatch: Option<VersionMismatchReport>,
    /// The replicated-schema hash clients must match ([`NetServer::set_schema_hash`]); `None`
    /// compares no schema.
    schema_hash: Option<u64>,
    /// The typed reason of the last version or build refusal (ADR-16185).
    last_refusal: Option<RefusalReason>,
    minter: CookieMinter,
    gate: PasswordGate,
    /// Wrong-password counts and waits per address block (ADR-14597).
    password_failures: PasswordBackoffTable,
    /// Strikes and automatic bans per address block (ADR-16173).
    abuse: AbuseTable,
    /// The tick timeline's number (ADR-14597): `None` until the first [`NetServer::skip_ticks`],
    /// then bumped by each. Tick syncs carry it after their clock stamp once it is `Some`, and a
    /// client re-anchors its tick estimate when it sees a newer one.
    timeline: Option<u8>,
    identity: Option<ServerIdentity>,
    pending: PendingTable,
    key_governor: HandshakeGovernor,
    /// Pre-proof answers (ADR-4936): per-prefix fair shares under the server-wide cap, with a
    /// refund when the cookie of that exact answer comes back, once (spec 120 § 11.4, ADR-8718,
    /// ADR-8764).
    answer_governor: crate::answer_share::AnswerShare,
    session: Session,
    /// Join attempts per source, after the cookie proved the address.
    joins: SourceLimiter,
    /// Key exchanges per source, after the cookie proved the address: each costs curve work.
    key_exchanges: SourceLimiter,
    /// Join answers that made a peer, so a copy from another port of the IP makes no second one.
    admitted: AdmittedNonces,
    /// Every `ServerEvent::Rejected` counted per peer and code, peers that left included
    /// (KI-NT-025, ADR-10077; `net.rejections`).
    rejections_by_peer: crate::status::RejectionsByPeer,
    presentation: Option<crate::PresentationGate>,
    conns: BTreeMap<PeerId, PeerConn>,
    /// Session token -> peer, so a record from a new address finds its peer in one probe
    /// (ADR-8299).
    tokens: HashMap<u32, PeerId>,
    /// Trial opens per (peer, candidate address) per second (ADR-8299, adversarial row 12).
    path_limiter: CandidateLimiter,
    /// The shared uplink (spec 120 § 4.2 item 8), when configured.
    uplink: Option<crate::cc::SharedUplink>,
    driver: TickDriver<G::Input>,
    /// Inputs that arrived past the input buffer, per peer, held until the buffer reaches them:
    /// their datagram is acknowledged, and the client takes that as delivery and does not send
    /// them again (ADR-11160 (3)). At most `MAX_UNACKED_INPUTS` per peer, each at most
    /// `MAX_UNACKED_INPUTS` ticks past the buffer.
    early_inputs: HashMap<PeerId, BTreeMap<u64, G::Input>>,
    conditioner: NetConditioner,
    governor: ReliableSendGovernor<PeerId>,
    /// Out-of-order reliable fragments stored across every peer (spec 120 § 5.2).
    reassembly: ReassemblyBudget,
    /// The inbound rates in force (ADR-8181).
    inbound_rates: InboundRates,
    /// Datagrams of this receive one connected peer may have handled.
    peer_slice: u32,
    /// Datagrams of this receive not attributed to a connected peer that got real work.
    unattributed: usize,
    /// The same, per source prefix (`version_probe::probe_prefix`), for this receive only.
    unattributed_by_prefix: HashMap<std::net::IpAddr, u32>,
    /// Storage of a batched read (`RECV_BATCH` datagrams), kept between receives.
    rx_batch: Vec<u8>,
    /// Peer-record AEAD opens of this receive (`open_peer_record`), good or failed: a batched read
    /// stops at [`MAX_DATAGRAMS_READ_PER_RECEIVE`] of them (KI-NT-018 (d), ADR-10562).
    peer_opens: usize,
    /// Storage [`NetServer::send`] encodes into before it copies the message at its exact size
    /// (ADR-10081).
    encode_scratch: Vec<u8>,
    /// The compression stage's working memory, allocated at its first message.
    compressor: PayloadCompressor,
    /// What the compression stage did, over every peer since the server started.
    compression: PayloadCompressionStats,
    /// The order [`NetServer::flush`] serves its peers in (ADR-10614): reused storage.
    flush_order: Vec<PeerId>,
    /// What [`ServerConfig::flush_budget`] has spent and who waits for its next window.
    flush_meter: FlushMeter,
    events: VecDeque<ServerEvent<G>>,
    totals: EndpointTotals,
    token_counter: u64,
    /// The host calls [`NetServer::release_spread`] between ticks: every connection may spread
    /// its unreliable datagrams (ADR-12283, [`NetServer::set_spread_unreliable`]).
    spread_unreliable: bool,
    /// Dormant players by id (spec 120 § 10.3).
    dormant: BTreeMap<PeerId, Dormant>,
    /// Per-address slots held for players that left on purpose holding a ticket (ADR-8733).
    address_holds: crate::address_hold::AddressHolds,
    /// The held slot each peer claimed by its join and has not confirmed yet (ADR-8883): spent,
    /// and counted in `held_slot_returns`, at its first authenticated payload; spent uncounted when
    /// the peer is gone first (a dormant peer keeps its claim).
    hold_claims: HashMap<PeerId, [u8; RESUME_TICKET_BYTES]>,
    ticket_counter: u64,
    /// The keys of the resumption tickets (wire 6, ADR-8858): stateless, rotated every resume
    /// Peers brought over from a lost host ([`NetServer::adopt_dormant`]) that have not left since.
    /// The lost host checked their password, so their ticket admits them without a new proof
    /// (ADR-17781).
    adopted: BTreeSet<PeerId>,
    /// grace.
    ticket_keys: TicketKeys,
    /// Why the last `ResumeInit` was not resumed.
    last_resume_refusal: Option<ResumeRefusal>,
    /// Pending one-round-trip resumes (ADR-8858 A1, A3-A5): answered, not yet confirmed.
    resumes: ResumeRegister,
    /// Resumes not answered or not admitted, by [`ResumeRefusal::index`].
    resume_refusals: [u64; ResumeRefusal::ALL.len()],
    now_ms: u64,
    /// A first clock sample of zero is distinct from a server that has never run.
    clock_started: bool,
    /// On a standby socket only the initial challenge and key exchange are permitted.
    preparing_handoff: bool,
    /// The unix-epoch second the monotonic clock started from (the wall second at
    /// construction). Until the host injects a clock explicitly, ban decisions read
    /// `unix_base_s + now_ms / 1000`, so a directly driven server still honors timed bans
    /// (ADR-5444).
    unix_base_s: u64,
    /// Unix-epoch seconds on the injected clock, for ban decisions (ADR-4772). Derived from
    /// [`Self::unix_base_s`] and the monotonic progression until the first
    /// [`Self::set_unix_now_s`]; afterwards the injected value alone drives it.
    now_unix_s: u64,
    /// True after the first [`Self::set_unix_now_s`]; the injected clock replaces the derivation.
    unix_injected: bool,
    /// The listen server's in-process player ([`NetServer::enable_local_seat`], ADR-16182).
    local: Option<local_seat::LocalSeat<G::Message>>,
    /// The inbox bound a local seat gets ([`NetServer::set_local_inbox_capacity`]).
    local_inbox_capacity: usize,
    /// Store-ticket hook. `None` leaves admission unchanged.
    ticket_check: Option<Box<dyn JoinTicketCheck>>,
    /// Display-name hook. `None` admits every name `NetGame::validate_join` admits.
    display_name_check: Option<Box<DisplayNameCheck>>,
    closed: bool,
    _game: PhantomData<fn() -> G>,
}

impl<G: NetGame, S: DatagramSocket> std::fmt::Debug for NetServer<G, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetServer")
            .field("game", &G::GAME_ID)
            .field("peers", &self.session.len())
            .field("tick", &self.driver.tick())
            .finish_non_exhaustive()
    }
}

impl<G: NetGame, S: DatagramSocket> NetServer<G, S> {
    /// A server on `socket` with a fresh random secret.
    pub fn new(socket: S, config: ServerConfig) -> Self {
        Self::with_secret(socket, config, fresh_secret())
    }

    /// A server with a fixed secret (deterministic tests).
    pub fn with_secret(mut socket: S, config: ServerConfig, secret: [u8; 32]) -> Self {
        crate::socket::raise_server_send_buffer(&mut socket, config.max_peers);
        let minter = CookieMinter::new(secret);
        let gate = match &config.password {
            Some(pw) => {
                let mut salt = [0u8; 16];
                salt.copy_from_slice(&blake3::keyed_hash(&secret, b"regia_net salt").as_bytes()[..16]);
                PasswordGate::with_password(pw, salt)
            }
            None => PasswordGate::open(),
        };
        let identity = config
            .crypto
            .can_encrypt()
            .then(|| {
                config
                    .identity
                    .clone()
                    .or_else(|| ServerIdentity::derived(&secret))
            })
            .flatten();
        let unix_base_s = crate::session::unix_now_s();
        Self {
            socket,
            relay_ips: Vec::new(),
            key_exchanges_this_receive: 0,
            deferred_key_inits: VecDeque::new(),
            protocol_id: protocol_id::<G>(),
            runtime_content: None,
            probe: ProbeResponder::with_secret(
                VersionStamp::of::<G>(),
                crate::version_probe::PROBE_ANSWERS_PER_PREFIX_PER_S,
                blake3::derive_key("regia_net probe limiter v1", &secret),
            ),
            version_mismatch: None,
            schema_hash: None,
            last_refusal: None,
            minter,
            gate,
            identity,
            pending: PendingTable::new(config.max_peers.saturating_add(config.max_spectators)),
            key_governor: HandshakeGovernor::new(config.max_handshakes_per_s),
            answer_governor: crate::answer_share::AnswerShare::new(config.pre_proof_answers_per_s),
            session: Session::with_spectator_cap(config.max_peers, config.max_spectators, config.health),
            joins: SourceLimiter::new(
                config.handshakes_per_ip_per_s,
                MAX_HANDSHAKE_SOURCES,
                blake3::derive_key("regia_net join limiter v1", &secret),
            ),
            key_exchanges: SourceLimiter::new(
                config.handshakes_per_ip_per_s,
                MAX_HANDSHAKE_SOURCES,
                blake3::derive_key("regia_net key exchange limiter v1", &secret),
            ),
            admitted: AdmittedNonces::default(),
            rejections_by_peer: crate::status::RejectionsByPeer::default(),
            presentation: None,
            conns: BTreeMap::new(),
            tokens: HashMap::new(),
            uplink: (config.shared_uplink || config.uplink_bytes_per_second > 0)
                .then(|| crate::cc::SharedUplink::new(config.uplink_bytes_per_second)),
            path_limiter: CandidateLimiter::new(
                REBIND_ATTEMPTS_PER_S,
                blake3::derive_key("regia_net path candidate limiter v1", &secret),
            ),
            driver: {
                // Spec 120 § 6.3: an input that misses its tick merges into the next one.
                let mut driver = TickDriver::new(config.input_buffer_ticks);
                driver.set_late_merge(Some(<G::Input as NetCodec>::merge_late));
                driver
            },
            early_inputs: HashMap::new(),
            conditioner: NetConditioner::new(config.conditioner.clone()),
            governor: ReliableSendGovernor::new(config.reliable_msgs_per_s),
            reassembly: ReassemblyBudget::new(config.reassembly_budget_bytes()),
            inbound_rates: config.inbound.resolve(
                config.tick_rate_hz,
                config.link.max_packet_bytes,
                config.link.max_packets_per_poll,
                MAX_PEER_MESSAGES_PER_RECEIVE,
            ),
            peer_slice: MIN_PEER_SLICE,
            unattributed: 0,
            unattributed_by_prefix: HashMap::new(),
            rx_batch: Vec::new(),
            peer_opens: 0,
            encode_scratch: Vec::new(),
            compressor: PayloadCompressor::default(),
            compression: PayloadCompressionStats::default(),
            flush_order: Vec::new(),
            flush_meter: FlushMeter::default(),
            events: VecDeque::new(),
            totals: EndpointTotals::default(),
            token_counter: 0,
            spread_unreliable: false,
            dormant: BTreeMap::new(),
            address_holds: crate::address_hold::AddressHolds::default(),
            hold_claims: HashMap::new(),
            ticket_counter: 0,
            ticket_keys: TicketKeys::new(&secret, config.resume_grace_ms),
            last_resume_refusal: None,
            resumes: ResumeRegister::new(config.max_peers.saturating_add(config.max_spectators)),
            spectators: SpectatorTotals::default(),
            spectator_tick: None,
            adopted: BTreeSet::new(),
            password_failures: PasswordBackoffTable::new(),
            abuse: AbuseTable::new(),
            timeline: None,
            resume_refusals: [0; ResumeRefusal::ALL.len()],
            now_ms: 0,
            clock_started: false,
            preparing_handoff: false,
            unix_base_s,
            now_unix_s: unix_base_s,
            unix_injected: false,
            local: None,
            local_inbox_capacity: local_seat::LOCAL_SEAT_INBOX_MESSAGES,
            ticket_check: None,
            display_name_check: None,
            closed: false,
            config,
            _game: PhantomData,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Replaces [`ServerConfig::max_peers_per_ip`] (`0` = no limit) for joins from now on. Peers
    /// already admitted stay (ADR-10900: the lobby hub applies its `hub.toml` limit this way).
    pub fn set_max_peers_per_ip(&mut self, cap: usize) {
        self.config.max_peers_per_ip = cap;
    }

    /// Replaces [`ServerConfig::max_peers`] for joins from now on (ADR-16453). Peers and dormant
    /// holds already admitted stay: a lower cap refuses new joins with `full` until the count
    /// falls under it. The handshake table, the resume register and a derived reassembly budget
    /// ([`ServerConfig::reassembly_budget_bytes`]) are resized to match; spectator slots do not
    /// change.
    pub fn set_max_peers(&mut self, max_peers: usize) {
        self.session.set_max_peers(max_peers);
        self.config.max_peers = self.session.max_peers();
        let slots = self.config.max_peers.saturating_add(self.config.max_spectators);
        self.pending.set_max_peers(slots);
        self.resumes.set_max_peers(slots);
        self.reassembly.set_limit(self.config.reassembly_budget_bytes());
    }

    /// Replaces [`ServerConfig::max_handshakes_per_s`] (server-wide key exchanges per second) and
    /// [`ServerConfig::handshakes_per_ip_per_s`] (proved handshake packets per address block per
    /// second, burst twice that); `0` lifts either limit (ADR-16453). What the current second and
    /// each address's bucket already spent counts against the new rates, so a change neither
    /// refills nor empties them; links already open are not touched.
    pub fn set_handshake_rates(&mut self, max_per_s: u32, per_ip_per_s: u32) {
        self.config.max_handshakes_per_s = max_per_s;
        self.config.handshakes_per_ip_per_s = per_ip_per_s;
        self.key_governor.set_per_second(max_per_s);
        self.joins.set_per_second(per_ip_per_s);
        self.key_exchanges.set_per_second(per_ip_per_s);
    }

    /// Replaces the silence timeouts of [`ServerConfig::health`] (ADR-16453), sanitized as
    /// [`TimeoutPolicy::sanitized`] does: from the next update a peer silent for the new
    /// `timeout_ms` is removed and one silent for `interrupt_ms` is reported interrupted, peers
    /// already connected included. The flag thresholds stay. A peer with its own override
    /// ([`Self::set_peer_timeout`]) keeps that override; the new policy is the base it is applied to.
    pub fn set_timeouts(&mut self, policy: TimeoutPolicy) {
        self.config.health = self.config.health.with_timeouts(policy.sanitized());
        self.session.set_policy(self.config.health);
    }

    /// Overrides the silence timeout of the live peer `peer`, and the interruption threshold
    /// that follows from it ([`PeerTimeout::apply`], ADR-16453). Other peers keep the configured
    /// policy. [`PeerTimeout::Never`] is meant for the in-process player of a listen server only:
    /// that peer then ends only on a goodbye, a kick, a ban, [`Self::drop_quietly`] or a protocol
    /// failure, never on silence. The override is forgotten when the peer leaves (a dormant hold
    /// too), so a later peer under the same id starts at the default. `false` when `peer` is not
    /// live.
    pub fn set_peer_timeout(&mut self, peer: PeerId, timeout: PeerTimeout) -> bool {
        let set = self.session.set_peer_timeout(peer, timeout);
        if set {
            tracing::info!(target: "regia_net", %peer, timeout = ?timeout, "peer silence timeout overridden");
        }
        set
    }

    /// The silence override of `peer` ([`Self::set_peer_timeout`]); [`PeerTimeout::Default`] for
    /// a peer without one or an unknown peer.
    #[must_use]
    pub fn peer_timeout(&self, peer: PeerId) -> PeerTimeout {
        self.session.peer_timeout(peer)
    }

    /// Limits what the server sends to `peer` to `pacing` (ADR-16453): a token bucket of
    /// `burst_bytes` refilled at `bytes_per_second`, counted in packet body bytes (the unit of
    /// [`crate::LinkStats::bytes_sent`]). It applies with the rate controller on or off; with it
    /// on, the tighter of the two paces the peer. Acknowledgments and loss probes are never held
    /// but are counted; essential records keep their priority while the bucket is out of debt.
    /// `None` clears the limit and restores the ordinary policy.
    ///
    /// # Errors
    ///
    /// [`SendError::NotConnected`] for an unknown peer.
    pub fn set_peer_pacing(
        &mut self,
        peer: PeerId,
        pacing: Option<crate::connection::PeerPacing>,
    ) -> Result<(), SendError> {
        let pc = self.conns.get_mut(&peer).ok_or(SendError::NotConnected)?;
        pc.conn.set_peer_pacing(pacing);
        Ok(())
    }

    /// The send limit set on `peer` by [`Self::set_peer_pacing`] (`None` for none, or an unknown
    /// peer).
    #[must_use]
    pub fn peer_pacing(&self, peer: PeerId) -> Option<crate::connection::PeerPacing> {
        self.conns.get(&peer)?.conn.peer_pacing()
    }

    /// Replaces [`ServerConfig::reliable_msgs_per_s`] (`0` = unlimited) for every peer, those
    /// already connected included, from the current one-second window on.
    pub fn set_reliable_msgs_per_s(&mut self, per_s: u32) {
        self.config.reliable_msgs_per_s = per_s;
        self.governor.set_per_second(per_s);
    }

    /// Replaces the password gate for subsequent admissions with a fresh salt.
    /// `None` opens the server; `Some("")` is an empty password, as at construction.
    /// Existing peers, the match tick, and authenticated credential resumes are retained.
    /// Fresh/full handshakes still check the current gate.
    /// A join holding an older challenge may need to retry with a fresh one.
    pub fn set_password(&mut self, password: Option<String>) {
        self.gate = match password.as_deref() {
            Some(password) => {
                let mut salt = [0; 16];
                salt.copy_from_slice(&fresh_secret()[..16]);
                PasswordGate::with_password(password, salt)
            }
            None => PasswordGate::open(),
        };
        self.config.password = password;
        // Counts against the old password say nothing about guesses at the new one.
        self.password_failures.clear();
    }

    /// Installs the store-ticket hook. It runs after the password gate, after
    /// `NetGame::validate_join`, and after the live-peer, per-address and capacity checks,
    /// immediately before the peer is added. A refusal denies the join with detail
    /// `ticket_refused`. A successful check's store session is ended when that peer leaves and
    /// when admission still fails afterwards. Replacing the hook drops the previous one. The host
    /// password stays the access control: a wrong password never reaches the hook.
    pub fn set_ticket_check(&mut self, check: impl JoinTicketCheck + 'static) {
        self.ticket_check = Some(Box::new(check));
    }

    /// Installs the display-name hook: it gets the joining player's name (the `name` of the join
    /// token, the same bytes a resume presents) right after `NetGame::validate_join` passes. `Err`
    /// denies the join with [`DenyReason::InvalidJoin`] and the hook's text as the detail, as a
    /// `validate_join` refusal does; a resume whose name it refuses is answered `Malformed`, so
    /// the client falls back to a full handshake and gets that deny. Replaces an earlier hook.
    /// Without a hook every name is admitted.
    pub fn set_display_name_check(
        &mut self,
        check: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    ) {
        self.display_name_check = Some(Box::new(check));
    }

    /// Removes the display-name hook ([`Self::set_display_name_check`]).
    pub fn clear_display_name_check(&mut self) {
        self.display_name_check = None;
    }

    /// The display-name hook's verdict on `name` (`Ok` without a hook).
    fn check_display_name(&self, name: &str) -> Result<(), String> {
        self.display_name_check
            .as_ref()
            .map_or(Ok(()), |check| check(name))
    }

    /// Applies a late store verdict for a peer the hook admitted as [`TicketVerdict::Pending`].
    ///
    /// `admitted == true` leaves the peer in place. The store session still ends when the peer
    /// leaves. `false` removes the peer with [`DisconnectReason::Kicked`] and ends the session.
    /// Returns false when `peer` is not connected or joined with no ticket.
    pub fn finish_ticket(&mut self, peer: PeerId, admitted: bool) -> bool {
        let has_ticket = self.conns.get(&peer).is_some_and(|pc| pc.store_ticket.is_some());
        if !has_ticket {
            return false;
        }
        if admitted {
            return true;
        }
        self.drop_peer(peer, DisconnectReason::Kicked, true)
    }

    /// The bound address.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.socket.local_addr().ok()
    }

    /// Enables presentation readiness at the current server time. Call when level 1 becomes
    /// active and keep the handle with the match rules. Repeated calls share the same clock
    /// and opening decision. Only player connections participate.
    pub fn presentation_gate(&mut self) -> crate::PresentationGate {
        self.presentation
            .get_or_insert_with(|| {
                let mut level = crate::presentation::Presentation::new(1, self.now_ms);
                for peer in self.session.peers().filter(|p| p.role == PeerRole::Player) {
                    let capable = self.session.is_local(peer.id)
                        || self.conns.get(&peer.id).is_some_and(|pc| pc.presentation_capable);
                    level.join(
                        crate::NetPlayerId {
                            peer: peer.id,
                            local: 0,
                        },
                        capable,
                    );
                }
                crate::PresentationGate::new(level, self.now_ms)
            })
            .clone()
    }

    /// Starts a fresh wait on level activation. Assign each load a fresh id, also when the map
    /// repeats. The same id is idempotent and an existing handle follows subsequent levels.
    pub fn begin_presentation_level(&mut self, travel_id: u32) {
        self.presentation_gate()
            .lock()
            .level
            .travel(travel_id, self.now_ms);
    }

    /// Checks for an opening. Enable the gate at activation to include time before the first poll.
    pub fn presentation_barrier(&mut self) -> crate::PresentationBarrier {
        self.presentation_gate().poll()
    }

    /// Peers and bans.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The server's socket (read), e.g. a [`crate::HybridSocket`]'s counters.
    pub fn socket(&self) -> &S {
        &self.socket
    }

    /// The tick driver (read).
    pub fn driver(&self) -> &TickDriver<G::Input> {
        &self.driver
    }

    /// The tick driver (write), for games that drive ticks themselves.
    pub fn driver_mut(&mut self) -> &mut TickDriver<G::Input> {
        &mut self.driver
    }

    /// Endpoint counters.
    pub fn totals(&self) -> EndpointTotals {
        self.totals
    }

    /// The server-wide reassembly budget: its limit and the out-of-order reliable bytes all peers
    /// hold now (spec 120 § 5.2, ADR-7981).
    pub fn reassembly_budget(&self) -> ReassemblyBudget {
        self.reassembly
    }

    /// The public key clients pin; `None` when this server does not encrypt.
    pub fn server_key(&self) -> Option<ServerKey> {
        self.identity.as_ref().map(ServerIdentity::public)
    }

    /// True when `peer`'s link is sealed.
    pub fn peer_sealed(&self, peer: PeerId) -> bool {
        self.conns.get(&peer).is_some_and(|pc| pc.link.is_some())
    }

    /// The Noise handshake hash of `peer`'s sealed link (channel binding: both sides of one link
    /// hold the same 32 bytes, no other link does); `None` for a plain or unknown peer.
    pub fn peer_handshake_hash(&self, peer: PeerId) -> Option<[u8; 32]> {
        self.conns
            .get(&peer)
            .and_then(|pc| pc.link.as_ref())
            .map(|link| *link.handshake_hash())
    }

    /// Replaces the outbound conditioner configuration.
    pub fn set_conditioner(&mut self, config: ConditionerConfig) {
        self.conditioner.set_config(config);
    }

    /// The conditioner.
    pub fn conditioner(&self) -> &NetConditioner {
        &self.conditioner
    }

    /// Next queued event.
    pub fn poll_event(&mut self) -> Option<ServerEvent<G>> {
        self.events.pop_front()
    }

    /// Unix-epoch seconds on the clock ban decisions read (ADR-4772): the wall second at
    /// construction plus the monotonic progression, until the first [`Self::set_unix_now_s`]
    /// replaces the derivation with the injected value.
    pub fn now_unix_s(&self) -> u64 {
        self.now_unix_s
    }

    /// Injects the unix-epoch second for ban decisions (`is_banned` checks, [`Self::ban`] and
    /// [`Self::ban_ip`] expiries). The owning layer sets it once per step from its own clock;
    /// tests and replays supply the recorded value so the peer set is a function of the session
    /// inputs, not of the host's system clock. The injection takes over from the derived clock
    /// for good: a session layer that injects keeps injecting every step.
    pub fn set_unix_now_s(&mut self, now_unix_s: u64) {
        self.now_unix_s = now_unix_s;
        self.unix_injected = true;
    }

    /// Recomputes the derived unix clock after `now_ms` moved. A no-op once the host injected a
    /// clock explicitly (ADR-4772): the injected value is authoritative from then on.
    fn stamp_unix_clock(&mut self) {
        if !self.unix_injected {
            self.now_unix_s = self.unix_base_s.saturating_add(self.now_ms / 1000);
        }
    }

    /// Marks `ip` as a relay's address (spec 120 § 10.6, ADR-8183): every client that relay
    /// forwards shares this IP, each on its own allocation port, so the per-IP peer cap
    /// (`ServerConfig::max_peers_per_ip`) and the per-IP handshake limits do not apply to it; the
    /// relay caps clients per host and per source itself, and the server-wide handshake limits
    /// still apply. At most 16 relay IPs are kept (the oldest is forgotten).
    pub fn add_relay_ip(&mut self, ip: std::net::IpAddr) {
        // A dual-stack socket reports an IPv4 relay in its IPv4-mapped form.
        let ip = ip.to_canonical();
        if self.relay_ips.contains(&ip) {
            return;
        }
        if self.relay_ips.len() >= 16 {
            self.relay_ips.remove(0);
        }
        self.relay_ips.push(ip);
    }

    /// Whether `ip` was marked with [`Self::add_relay_ip`].
    pub fn is_relay_ip(&self, ip: std::net::IpAddr) -> bool {
        self.relay_ips.contains(&ip.to_canonical())
    }

    /// A source the per-address caps and handshake limits do not bind: a relay's address
    /// ([`Self::add_relay_ip`]) or the in-process side of the socket
    /// ([`DatagramSocket::carries_in_process`], ADR-16182), which many local clients share and
    /// the network cannot reach.
    fn is_shared_source(&self, ip: std::net::IpAddr) -> bool {
        self.is_relay_ip(ip) || self.socket.carries_in_process(ip)
    }

    /// The most recent monotonic transport time, in milliseconds. When moving a running
    /// server to a new loop, keep its clock origin or add this reading to the new elapsed
    /// time. The simulation tick is independent of this clock.
    pub fn clock_ms(&self) -> u64 {
        self.now_ms
    }

    fn advance_clock(&mut self, now_ms: u64) {
        self.now_ms = self.now_ms.max(now_ms);
        if !self.clock_started {
            // Only adopted holds can precede service. A successor may already have spent
            // minutes as a client in this clock domain before its server was constructed.
            self.clock_started = true;
            for hold in self.dormant.values_mut() {
                hold.until_ms = self.now_ms.saturating_add(self.config.resume_grace_ms);
            }
        }
        if let Some(gate) = &self.presentation {
            gate.lock().now_ms = self.now_ms;
        }
    }

    /// Services a spare socket without admitting anyone or consuming a resume ticket.
    pub(crate) fn prepare_handoff(&mut self, now_ms: u64) {
        self.preparing_handoff = true;
        self.receive(now_ms);
        self.flush(now_ms);
        self.preparing_handoff = false;
    }

    /// Recovers the bound socket when preparation is canceled.
    pub(crate) fn standby_socket(self) -> S {
        self.socket
    }

    /// Reads and handles every waiting datagram, then removes silent peers and kicks peers whose
    /// store ticket was refused late (`JoinTicketCheck::take_refusals`).
    pub fn receive(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("regia_net::server_receive").entered();
        self.advance_clock(now_ms);
        self.stamp_unix_clock();
        let now = self.now_ms;
        for pc in self.conns.values_mut() {
            pc.unreliable = 0;
            pc.reliable = 0;
            pc.accept_resent = false;
            pc.inbound.begin_receive(now);
            // The poll's wait, for the transit deviation (ADR-10518).
            pc.conn.note_poll(now);
        }
        let share = MAX_DATAGRAMS_PER_RECEIVE / self.conns.len().max(1);
        self.peer_slice = u32::try_from(share).unwrap_or(u32::MAX).max(MIN_PEER_SLICE);
        self.unattributed = 0;
        self.peer_opens = 0;
        if !self.unattributed_by_prefix.is_empty() {
            self.unattributed_by_prefix.clear();
        }
        self.key_exchanges_this_receive = 0;
        self.run_deferred_key_inits();
        if self.socket.batches_receive() {
            self.read_batched();
        } else {
            let mut buf = [0u8; MAX_DATAGRAM_BYTES];
            for _ in 0..MAX_DATAGRAMS_READ_PER_RECEIVE {
                match self.socket.recv_from(&mut buf) {
                    Ok(Some((n, from))) => {
                        self.totals.datagrams_in += 1;
                        self.handle_datagram(&buf[..n], from);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        self.totals.socket_errors += 1;
                        tracing::debug!(error = %e, "regia_net server receive error");
                        break;
                    }
                }
            }
        }
        self.end_inbound_receive();
        let base = self.config.health.timeouts();
        let interrupt_ms = base.sanitized().interrupt_ms;
        // Silent for the interrupt time, or the rate controller's circuit breaker tripped: the path
        // cannot carry even the essential floor (spec 120 § 4.2 item 4). A peer with a silence
        // override is judged by its own threshold; a `Never` peer is never interrupted by silence
        // (ADR-16453).
        let interrupted: Vec<_> = self
            .session
            .peers()
            .filter(|p| {
                let threshold = match self.session.peer_timeout(p.id) {
                    PeerTimeout::Default => Some(interrupt_ms),
                    own => own.apply(base).map(|t| t.interrupt_ms),
                };
                !p.interrupted
                    && !self.session.is_local(p.id)
                    && (threshold.is_some_and(|ms| self.now_ms.saturating_sub(p.last_seen_ms) >= ms)
                        || self
                            .conns
                            .get(&p.id)
                            .is_some_and(|pc| pc.conn.rate_controller().breaker_tripped()))
            })
            .map(|p| p.id)
            .collect();
        for peer in interrupted {
            if let Some(p) = self.session.peer_mut(peer) {
                p.interrupted = true;
            }
            // The server keeps its keepalive floor toward a silent peer: only the client backs
            // off to probes (spec 120 § 10.2). A client that still hears the server must not see
            // gaps longer than its own interruption threshold (ADR-7995).
            self.events.push_back(ServerEvent::PeerInterrupted { peer });
            let now = self.now_ms;
            if let Some(change) = self
                .conns
                .get_mut(&peer)
                .and_then(|pc| pc.quality.set_interrupted(true, now))
            {
                self.events.push_back(quality_event(peer, change));
            }
        }
        for peer in self.session.timed_out(self.now_ms) {
            self.drop_peer(peer, DisconnectReason::Timeout, true);
        }
        let now = self.now_ms;
        let expired: Vec<PeerId> = self
            .dormant
            .iter()
            .filter(|(_, d)| now >= d.until_ms)
            .map(|(p, _)| *p)
            .collect();
        for peer in expired {
            self.end_dormancy(peer, DisconnectReason::Timeout);
        }
        self.pending.expire(self.now_ms);
        // Swept here as well as on the join paths, so the holds of players who left end with
        // their grace while no join arrives, and `tables().address_holds` counts live holds only.
        // The admitted join answers likewise leave once their cookie window closes, and idle
        // answer-share prefixes at the next second.
        self.address_holds.expire(self.now_ms);
        self.admitted.expire(self.now_ms);
        self.answer_governor.roll(self.now_ms);
        self.totals.resume_lapsed += self.resumes.expire(self.now_ms) as u64;
        // Both are otherwise pruned only by the next join, so an idle server would keep lapsed
        // holds (with their tickets) and admitted nonces until one came. Each pops from the front
        // of a deque pushed in expiry order (`now_ms` is monotonic and the grace is fixed), so the
        // expiry is O(lapsed), never a scan of the whole table per packet.
        self.address_holds.expire(self.now_ms);
        self.admitted.expire(self.now_ms);
        // Here, not in `update`: the ECS loop calls `receive` and `flush` only.
        self.apply_ticket_refusals();
    }

    /// Handles the `KeyInit`s an earlier `receive` deferred, oldest first, up to this receive's
    /// key-exchange budget; the rest wait again in the same order.
    fn run_deferred_key_inits(&mut self) {
        if self.deferred_key_inits.is_empty() {
            return;
        }
        let mut waiting = std::mem::take(&mut self.deferred_key_inits);
        while self.key_exchanges_this_receive < MAX_KEY_EXCHANGES_PER_RECEIVE {
            let Some((body, from)) = waiting.pop_front() else {
                break;
            };
            self.on_key_init(&body, from);
        }
        // `on_key_init` defers nothing while the budget lasts, so the queue is empty here and the
        // older entries go back ahead of anything a later pass adds.
        waiting.append(&mut self.deferred_key_inits);
        self.deferred_key_inits = waiting;
    }

    /// Keeps a `KeyInit` over this receive's key-exchange budget for the next receive. A source
    /// already waiting has its entry replaced by the newer copy (a resend), so each source waits
    /// once; past [`MAX_DEFERRED_KEY_INITS`] the datagram is dropped and counted as refused.
    ///
    /// One address block may have as many waiting as [`ServerConfig::handshakes_per_ip_per_s`]
    /// admits in a second (a relay's and the in-process one excepted, which many clients share).
    /// That limit is charged only when an entry is handled, so without the share one address could
    /// fill the queue from many ports and every other joiner's `KeyInit` would be dropped.
    fn defer_key_init(&mut self, body: &[u8], from: SocketAddr) {
        if let Some(entry) = self.deferred_key_inits.iter_mut().find(|(_, f)| *f == from) {
            entry.0.clear();
            entry.0.extend_from_slice(body);
            return;
        }
        let share = match self.config.handshakes_per_ip_per_s {
            0 => MAX_DEFERRED_KEY_INITS,
            _ if self.is_shared_source(from.ip()) => MAX_DEFERRED_KEY_INITS,
            limit => (limit as usize).min(MAX_DEFERRED_KEY_INITS),
        };
        let full = self.deferred_key_inits.len() >= MAX_DEFERRED_KEY_INITS
            || share < MAX_DEFERRED_KEY_INITS
                && self
                    .deferred_key_inits
                    .iter()
                    .filter(|(_, f)| same_block(f.ip(), from.ip()))
                    .count()
                    >= share;
        if full {
            self.totals.handshakes_refused += 1;
            return;
        }
        self.deferred_key_inits.push_back((body.to_vec(), from));
    }

    /// Reads up to [`MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE`] datagrams, `RECV_BATCH` per call
    /// (KI-NT-020, ADR-10562), and handles each in arrival order, as the one-at-a-time read does.
    /// The read also stops once [`MAX_DATAGRAMS_READ_PER_RECEIVE`] datagrams cost a peer-record
    /// AEAD open: a forger with a copied token at a peer's validated address makes every datagram
    /// an open (ADR-8666 (3)), and the wider read must not raise that work above the single-read
    /// bound (KI-NT-018 (d)). The rest waits in the socket for the next receive, as before.
    fn read_batched(&mut self) {
        let mut storage = std::mem::take(&mut self.rx_batch);
        storage.resize(RECV_BATCH * MAX_DATAGRAM_BYTES, 0);
        let unspecified = SocketAddr::from(([0, 0, 0, 0], 0));
        let mut meta = [(0usize, unspecified); RECV_BATCH];
        let mut read = 0;
        while read < MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE
            && self.peer_opens < MAX_DATAGRAMS_READ_PER_RECEIVE
        {
            let want = RECV_BATCH.min(MAX_DATAGRAMS_READ_PER_BATCHED_RECEIVE - read);
            match self
                .socket
                .recv_batch(&mut storage, MAX_DATAGRAM_BYTES, &mut meta[..want])
            {
                Ok(n) => {
                    for (i, &(len, from)) in meta[..n].iter().enumerate() {
                        self.totals.datagrams_in += 1;
                        let at = i * MAX_DATAGRAM_BYTES;
                        self.handle_datagram(&storage[at..at + len.min(MAX_DATAGRAM_BYTES)], from);
                    }
                    read += n;
                    if n < want {
                        break; // The queue is empty.
                    }
                }
                Err(e) => {
                    self.totals.socket_errors += 1;
                    tracing::debug!(error = %e, "regia_net server receive error");
                    break;
                }
            }
        }
        self.rx_batch = storage;
    }

    /// Feeds each peer's flood timer with this receive and removes the peers that stayed over
    /// their inbound rate for `flood_disconnect_ms` (spec 120 § 11.3, ADR-8181).
    fn end_inbound_receive(&mut self) {
        let (now, limit) = (self.now_ms, self.config.inbound.flood_disconnect_ms);
        let flooded: Vec<PeerId> = self
            .conns
            .iter_mut()
            .filter_map(|(id, pc)| pc.inbound.end_receive(now, limit).then_some(*id))
            .collect();
        for peer in flooded {
            self.remove_for_flood(peer);
        }
    }

    /// Names and removes a flooding peer.
    fn remove_for_flood(&mut self, peer: PeerId) {
        let flood_ms = self.conns.get(&peer).map_or(0, |pc| pc.inbound.flood_ms());
        tracing::info!(target: "regia_net", %peer, flood_ms, "peer removed for flooding");
        self.totals.flood_disconnects += 1;
        self.raise_rejected(
            peer,
            RejectKind::Flood,
            WireError::Invalid("over the inbound rate"),
        );
        self.drop_peer(peer, DisconnectReason::Flood, true);
    }

    /// Raises [`ServerEvent::Rejected`] and counts it on the peer's row of
    /// [`Self::rejections_by_peer`] (KI-NT-025, ADR-10077).
    fn raise_rejected(&mut self, peer: PeerId, kind: RejectKind, error: WireError) {
        self.rejections_by_peer.note(peer.0, kind.as_str());
        self.events.push_back(ServerEvent::Rejected { peer, kind, error });
    }

    /// Every refusal this server raised as [`ServerEvent::Rejected`], counted per peer and
    /// lowercase code; a peer's row stays after it leaves, up to
    /// [`crate::status::MAX_REJECTION_PEERS`] peers (KI-NT-025, ADR-10077). The agent reads it as
    /// `net.rejections`.
    pub fn rejections_by_peer(&self) -> &crate::status::RejectionsByPeer {
        &self.rejections_by_peer
    }

    /// True when a datagram from `from` that no connected peer owns may still get real work this
    /// receive: inside the receive's budget, and inside its source prefix's part of it
    /// ([`MAX_UNATTRIBUTED_PER_PREFIX`], SP-48).
    fn take_unattributed(&mut self, from: SocketAddr) -> bool {
        if self.unattributed >= MAX_DATAGRAMS_PER_RECEIVE {
            self.totals.over_rate += 1;
            return false;
        }
        let prefix = self
            .unattributed_by_prefix
            .entry(crate::version_probe::probe_prefix(from.ip()))
            .or_insert(0);
        if *prefix >= MAX_UNATTRIBUTED_PER_PREFIX {
            self.totals.over_rate += 1;
            return false;
        }
        *prefix += 1;
        self.unattributed += 1;
        true
    }

    /// Charges one datagram of `len` bytes to `peer` before any cipher work; true when it is over
    /// the peer's rate or slice and must be dropped unopened (ADR-8181).
    fn over_rate(&mut self, peer: PeerId, len: usize) -> bool {
        if !self.config.inbound.enabled {
            return false;
        }
        let (now, slice) = (self.now_ms, self.peer_slice);
        let Some(pc) = self.conns.get_mut(&peer) else {
            return false;
        };
        match pc.inbound.admit_packet(now, len, slice) {
            PacketVerdict::Admit => false,
            PacketVerdict::OverRate => {
                self.totals.over_rate += 1;
                true
            }
        }
    }

    /// Gives `peer` back the rate tokens and slice place of an admitted sealed record that failed
    /// its open (ADR-8606): a forged or replayed record from the peer's address is not the peer's.
    fn refund_unopened(&mut self, peer: PeerId, len: usize) {
        if !self.config.inbound.enabled {
            return;
        }
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.inbound.refund_packet(len);
        }
    }

    /// Advances the authoritative tick by one: hands the inputs that arrived for it to `step` and
    /// updates each peer's missed-input count.
    pub fn advance_tick<F: FnMut(u64, &TickInputs<G::Input>)>(&mut self, step: F) -> TickInputs<G::Input> {
        // A simulation driven before any timed I/O starts the server at time zero.
        self.clock_started = true;
        let inputs = self.driver.advance(step);
        self.admit_early_inputs();
        let peers: Vec<PeerId> = self.driver.peers().collect();
        for peer in peers {
            let missed = self.driver.missed(peer);
            if let Some(p) = self.session.peer_mut(peer) {
                p.missed_input_ticks = missed;
            }
            if let Some(pc) = self.conns.get_mut(&peer) {
                pc.arrivals.note_missed(missed);
            }
        }
        inputs
    }

    /// Queues a game message for one peer.
    /// Returns the first codec error without queuing any bytes when encoding fails.
    /// With a local seat ([`Self::enable_local_seat`]), a send to the seat's id or to
    /// [`PeerId::SERVER`] goes to the seat's inbox ([`Self::poll_local_message`]) in process.
    pub fn send(&mut self, peer: PeerId, channel: Channel, message: &G::Message) -> Result<(), SendError> {
        let bytes = self.encode_game_message(message)?;
        if self.local_route(peer).is_some() {
            return self.deliver_local(channel, bytes.len(), message.clone());
        }
        let accepts = self.conns.get(&peer).is_some_and(|pc| pc.accepts_compressed);
        let packed = if accepts {
            self.compress_game_message(channel, message, &bytes)
        } else {
            Packed::Skipped
        };
        self.send_packed(peer, channel, bytes, packed)
    }

    /// The compression stage (ADR-16964) for `bytes`, `message` on the game lane. A message over
    /// the link's largest reliable message is left alone, so its send is refused as it is without
    /// the stage.
    fn compress_game_message(&mut self, channel: Channel, message: &G::Message, bytes: &[u8]) -> Packed {
        let config = &self.config.payload_compression;
        let max = self
            .config
            .link
            .max_reliable_message_bytes
            .min(MAX_RELIABLE_MESSAGE_LIMIT);
        let Some((_, body)) = bytes.split_first() else {
            return Packed::Skipped;
        };
        if !config.enabled
            || !channel.is_reliable()
            || body.len() < config.min_bytes
            || bytes.len() > max
            || !G::compress_payload(message)
        {
            return Packed::Skipped;
        }
        match self.compressor.pack(LANE_GAME_COMPRESSED, body) {
            Some(frame) => Packed::Smaller(frame),
            None => Packed::Raw,
        }
    }

    /// Queues the smaller of a message's two forms, and counts it once it is queued.
    fn send_packed(
        &mut self,
        peer: PeerId,
        channel: Channel,
        bytes: Vec<u8>,
        packed: Packed,
    ) -> Result<(), SendError> {
        let raw = bytes.len();
        let bytes = match packed {
            Packed::Skipped => return self.send_raw(peer, channel, bytes),
            Packed::Raw => bytes,
            Packed::Smaller(frame) => frame,
        };
        let sent = bytes.len();
        self.send_raw(peer, channel, bytes)?;
        self.compression.note(raw, sent);
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.compression.note(raw, sent);
        }
        Ok(())
    }

    /// `message` on the game lane, encoded into storage the server keeps and copied once at its
    /// exact size (ADR-10081): a writer that grows from empty reallocates about ten times for a
    /// 1 KiB message, once per peer per tick for a state message.
    fn encode_game_message(&mut self, message: &G::Message) -> Result<Vec<u8>, SendError> {
        let mut w = WireWriter::reusing(std::mem::take(&mut self.encode_scratch));
        w.u8(LANE_GAME);
        message.encode(&mut w);
        let scratch = w.finish_checked().map_err(|error| {
            self.totals.encode_errors += 1;
            SendError::Encode(error)
        })?;
        let bytes = scratch.clone();
        if scratch.capacity() <= ENCODE_SCRATCH_MAX_BYTES {
            self.encode_scratch = scratch;
        }
        Ok(bytes)
    }

    /// Queues a game message in the essential class, ahead of the reliable stream and inside the
    /// rate controller's essential floor: bridge input feedback (ADR-8032) and lockstep host
    /// frames (ADR-8487).
    pub(crate) fn send_essential_message(
        &mut self,
        peer: PeerId,
        message: &G::Message,
    ) -> Result<(), SendError> {
        if !self.conns.contains_key(&peer) {
            return Err(SendError::NotConnected);
        }
        let bytes = self.encode_game_message(message)?;
        let release = self.hold_tick();
        let pc = self.conns.get_mut(&peer).ok_or(SendError::NotConnected)?;
        if pc.delay.is_some() {
            return hold_for_spectator(
                pc,
                &mut self.spectators,
                release,
                self.config.spectator_delay_ticks,
                crate::spectator::HeldClass::Essential,
                bytes,
            );
        }
        pc.conn.send_essential(bytes, pc.header_bytes())
    }

    /// Queues a game message for every peer, the local seat included ([`Self::enable_local_seat`]);
    /// returns how many peers refused it.
    /// An encode failure is returned before any peer is sent a frame, and counted once.
    pub fn broadcast(&mut self, channel: Channel, message: &G::Message) -> Result<usize, SendError> {
        let bytes = self.encode_game_message(message)?;
        let len = bytes.len();
        let peers: Vec<(PeerId, bool)> = self
            .conns
            .iter()
            .map(|(peer, pc)| (*peer, pc.accepts_compressed))
            .collect();
        // Compressed once for every peer that takes it.
        let packed = if peers.iter().any(|(_, accepts)| *accepts) {
            self.compress_game_message(channel, message, &bytes)
        } else {
            Packed::Skipped
        };
        let refused = peers
            .into_iter()
            .filter(|(peer, accepts)| {
                let packed = if *accepts { packed.clone() } else { Packed::Skipped };
                self.send_packed(*peer, channel, bytes.clone(), packed).is_err()
            })
            .count();
        let local_refused =
            self.local.is_some() && self.deliver_local(channel, len, message.clone()).is_err();
        Ok(refused + usize::from(local_refused))
    }

    fn send_raw(&mut self, peer: PeerId, channel: Channel, bytes: Vec<u8>) -> Result<(), SendError> {
        if !self.conns.contains_key(&peer) {
            return Err(SendError::NotConnected);
        }
        if channel.is_reliable() && !self.governor.try_admit(peer, self.now_ms) {
            self.totals.rate_limited += 1;
            return Err(SendError::RateLimited);
        }
        let release = self.hold_tick();
        let pc = self.conns.get_mut(&peer).ok_or(SendError::NotConnected)?;
        if pc.delay.is_some() {
            return hold_for_spectator(
                pc,
                &mut self.spectators,
                release,
                self.config.spectator_delay_ticks,
                crate::spectator::HeldClass::Channel(channel),
                bytes,
            );
        }
        let header_bytes = pc.header_bytes();
        pc.conn.send(channel, bytes, header_bytes)
    }

    /// Removes a peer and tells it why.
    pub fn kick(&mut self, peer: PeerId, reason: DisconnectReason) -> bool {
        self.drop_peer(peer, reason, true)
    }

    /// Removes a peer without telling it (no disconnect datagram): for a link its client already
    /// replaced, such as the old link of a session's token takeover (spec 120 § 10.3).
    /// `PeerLeft` still reports `reason`.
    pub fn drop_quietly(&mut self, peer: PeerId, reason: DisconnectReason) -> bool {
        self.drop_peer(peer, reason, false)
    }

    /// Bans a peer's address block for `seconds` (`0` = permanently) and removes it, with every
    /// other peer of that block: its IPv4 address, or its whole IPv6 /64 (ADR-3283).
    /// The local seat ([`Self::enable_local_seat`]) has no address to ban: false.
    pub fn ban(&mut self, peer: PeerId, reason: &str, seconds: u64) -> bool {
        if self.session.is_local(peer) {
            return false;
        }
        let Some(ip) = self.session.peer(peer).map(|p| p.addr.ip()) else {
            return false;
        };
        self.ban_ip(ip, reason, seconds);
        true
    }

    /// Lifts the bans on `ip`'s block: the host's ([`Self::ban`], [`Self::ban_ip`]) and the abuse
    /// policy's (ADR-16173), whose strikes are forgotten with it. Any address of a banned IPv6 /64
    /// lifts it. True when one existed (ADR-2665 (4)).
    pub fn unban_ip(&mut self, ip: IpAddr) -> bool {
        let automatic = self.abuse.lift(ip, self.now_ms);
        self.session.unban(ip) || automatic
    }

    /// Whether a join from `ip` is refused as banned now: by the host's ban list
    /// ([`Session::is_banned`]) or by the abuse policy (ADR-16173).
    pub fn is_ip_banned(&self, ip: IpAddr) -> bool {
        self.session.is_banned(ip, self.now_unix_s) || self.abuse.is_banned(ip, self.now_ms)
    }

    /// Bans `ip`'s block (the IPv4 address, or the whole IPv6 /64, ADR-3283) for `seconds` (`0` =
    /// permanently), also when it holds no peer (a handshake flooder never gets one). Peers
    /// already in that block are removed.
    pub fn ban_ip(&mut self, ip: IpAddr, reason: &str, seconds: u64) {
        let expires = if seconds == 0 {
            0
        } else {
            self.now_unix_s.saturating_add(seconds)
        };
        self.session.ban(ip, reason.to_owned(), expires);
        self.drop_banned_block(ip);
    }

    /// Removes every peer in `ip`'s block with [`DisconnectReason::Banned`].
    fn drop_banned_block(&mut self, ip: IpAddr) {
        let on_ip: Vec<PeerId> = self
            .session
            .peers()
            .filter(|p| same_block(p.addr.ip(), ip))
            .map(|p| p.id)
            .collect();
        for peer in on_ip {
            self.drop_peer(peer, DisconnectReason::Banned, true);
        }
    }

    /// Bans exactly `ip` — no other address of its IPv6 /64 — for `seconds` (`0` = permanently).
    /// Only the peer at `ip` itself is removed. Mirrors an explicit `/128` of a `bans.ron`
    /// address entry so the game port refuses one address, not the block (ADR-4936).
    pub fn ban_ip_exact(&mut self, ip: IpAddr, reason: &str, seconds: u64) {
        let expires = if seconds == 0 {
            0
        } else {
            self.now_unix_s.saturating_add(seconds)
        };
        self.session.ban_exact(ip, reason.to_owned(), expires);
        let ip = ip.to_canonical();
        let on_ip: Vec<PeerId> = self
            .session
            .peers()
            .filter(|p| p.addr.ip().to_canonical() == ip)
            .map(|p| p.id)
            .collect();
        for peer in on_ip {
            self.drop_peer(peer, DisconnectReason::Banned, true);
        }
    }

    /// Requires a content hash known only at run time (a mounted content set, a `NetLink` app's
    /// replicated schema; ADR-7985): it goes into this server's version stamp, and a client whose
    /// stamp names another content hash is refused with `protocol_mismatch` and a
    /// `content_differs` detail. A client that predates stamps sends none and is not checked.
    /// Call it before clients join: peers already connected keep their link.
    pub fn set_content_hash(&mut self, content_hash: u64) {
        self.runtime_content = Some(content_hash);
        let mut stamp = self.probe.stamp().clone();
        stamp.content_hash = crate::payload::combined_content_hash(G::content_hash(), content_hash);
        self.probe.set_stamp(stamp);
    }

    /// Requires a replicated-schema hash (ADR-16185; a `NetLink` app's
    /// `regia_net::runtime::protocol_hash`): a client whose version extension names another
    /// schema is refused with `protocol_mismatch` and the typed reason `schema_mismatch` (or
    /// `old_client` / `new_client` when its version also differs). A client that sends no
    /// extension, or declares no schema, is not compared here. Call it before clients join.
    pub fn set_schema_hash(&mut self, schema_hash: u64) {
        self.schema_hash = Some(schema_hash);
    }

    /// The replicated-schema hash of [`NetServer::set_schema_hash`] (`None` = not checked).
    pub fn schema_hash(&self) -> Option<u64> {
        self.schema_hash
    }

    /// The version extension this server sends in a refusal: its schema and build hashes.
    fn version_extension(&self, refusal: Option<RefusalReason>) -> VersionExtension {
        VersionExtension {
            refusal,
            ..VersionExtension::new(self.schema_hash.unwrap_or(0), &self.config.build)
        }
    }

    /// The typed reason of the last version or build refusal this server sent (ADR-16185).
    pub fn last_refusal(&self) -> Option<RefusalReason> {
        self.last_refusal
    }

    /// The run-time content hash of [`NetServer::set_content_hash`] (`None` = not checked).
    pub fn content_hash(&self) -> Option<u64> {
        self.runtime_content
    }

    /// Replaces the versions this server announces in its version probe answers and
    /// `protocol_mismatch` denies (a session host announces its manifest's game version). The
    /// protocol id is not changed.
    pub fn set_version_stamp(&mut self, stamp: VersionStamp) {
        self.probe.set_stamp(stamp);
    }

    /// The versions this server announces (spec 120 § 12.2).
    pub fn version_stamp(&self) -> &VersionStamp {
        self.probe.stamp()
    }

    /// The version probe responder: answers and per-prefix sheds so far.
    pub fn probe_responder(&self) -> &ProbeResponder {
        &self.probe
    }

    /// The last join refused for `protocol_mismatch`, seen from the refused client (`net.status`
    /// `version_mismatch`).
    pub fn version_mismatch(&self) -> Option<&VersionMismatchReport> {
        self.version_mismatch.as_ref()
    }

    /// Proved handshake packets dropped by the per-address limit.
    pub fn handshakes_refused(&self) -> u64 {
        self.joins.refused_total() + self.key_exchanges.refused_total()
    }

    /// Tells every peer the server is closing and refuses new joins. Call [`NetServer::flush`]
    /// afterwards.
    pub fn shutdown(&mut self) {
        let peers: Vec<PeerId> = self.conns.keys().copied().collect();
        for peer in peers {
            self.drop_peer(peer, DisconnectReason::ServerShutdown, true);
        }
        self.closed = true;
        let dormant: Vec<PeerId> = self.dormant.keys().copied().collect();
        for peer in dormant {
            self.end_dormancy(peer, DisconnectReason::ServerShutdown);
        }
    }

    /// Removes a peer and tells it why, as [`Self::kick`] does, and holds its id, slot and
    /// ticket for the resume grace, as a timeout does (ADR-10088): the peer is
    /// [`ServerEvent::PeerDormant`], not `PeerLeft`, and a join with its ticket resumes it. For a
    /// layer above that ends a link whose player it still holds (the session's grace slot).
    /// With `resume_grace_ms` 0, for a spectator and on a closed server it is [`Self::kick`].
    pub fn kick_held(&mut self, peer: PeerId, reason: DisconnectReason) -> bool {
        self.drop_peer_with(peer, reason, true, true)
    }

    fn drop_peer(&mut self, peer: PeerId, reason: DisconnectReason, notify: bool) -> bool {
        self.drop_peer_with(peer, reason, notify, false)
    }

    /// [`Self::drop_peer`]; `hold` keeps the peer dormant whatever the reason, as a timeout does.
    fn drop_peer_with(&mut self, peer: PeerId, reason: DisconnectReason, notify: bool, hold: bool) -> bool {
        let Some(mut pc) = self.conns.remove(&peer) else {
            return false;
        };
        if let Some(gate) = &self.presentation {
            gate.lock().level.disconnect(peer);
        }
        if self.tokens.get(&pc.token) == Some(&peer) {
            self.tokens.remove(&pc.token);
        }
        self.reassembly.release(pc.conn.reliable_buffered_bytes());
        let addr = self.session.peer(peer).map(|p| p.addr);
        let abuse_ban = match addr {
            Some(addr) if pc.link.is_some() => self.strike_for_abuse(addr, reason),
            _ => None,
        };
        let was_player = self
            .session
            .peer(peer)
            .is_some_and(|p| p.role == PeerRole::Player);
        self.session.remove_peer(peer);
        self.driver.remove_peer(peer);
        self.early_inputs.remove(&peer);
        self.governor.remove(&peer);
        if notify && let Some(addr) = addr {
            for _ in 0..DISCONNECT_REPEATS {
                // A sealed goodbye gets a fresh counter each time, or the copies would be replays.
                let bytes = match pc.link.as_mut() {
                    Some(link) => link.seal(SealedKind::Disconnect, &[reason.to_u8()]).ok(),
                    None => {
                        let mut w = WireWriter::new();
                        w.raw(&connected_header(PacketKind::Disconnect, pc.token));
                        w.u8(reason.to_u8());
                        Some(w.finish())
                    }
                };
                if let Some(bytes) = bytes {
                    self.totals.sealed_out += u64::from(pc.link.is_some());
                    self.emit(bytes, addr);
                }
            }
        }
        if (reason == DisconnectReason::Timeout || hold)
            && self.config.resume_grace_ms > 0
            && !self.closed
            && was_player
        {
            // Spec 120 § 10.3: the slot and the id wait for the peer's ticket.
            self.session.reserve(peer);
            self.dormant.insert(
                peer,
                Dormant {
                    ticket: pc.ticket,
                    ip: addr.map(|a| a.ip()),
                    store_ticket: pc.store_ticket.take(),
                    retry_tickets: std::mem::take(&mut pc.retry_tickets),
                    epochs: pc.epochs,
                    until_ms: self.now_ms.saturating_add(self.config.resume_grace_ms),
                    grade: pc.quality.quality().grade,
                    role: PeerRole::Player,
                },
            );
            self.totals.dormant += 1;
            tracing::info!(target: "regia_net", %peer, "peer dormant: held for a resume");
            self.events.push_back(ServerEvent::PeerDormant { peer, reason });
            self.apply_abuse_ban(abuse_ban);
            return true;
        }
        // Not held as dormant: a held slot it claimed and never confirmed is free again.
        self.release_hold_claim(peer);
        self.adopted.remove(&peer);
        if reason == DisconnectReason::Left
            && self.config.resume_grace_ms > 0
            && !self.closed
            && was_player
            && let Some(addr) = addr
        {
            // ADR-8733: a player that says goodbye still holds its ticket; its block keeps the
            // slot for the grace, so another player of the same address cannot lock it out.
            self.address_holds.expire(self.now_ms);
            let until = self.now_ms.saturating_add(self.config.resume_grace_ms);
            self.address_holds.insert(addr.ip(), pc.ticket, until);
        }
        self.end_store_ticket(pc.store_ticket.as_deref());
        tracing::info!(target: "regia_net", %peer, reason = reason.as_str(), "peer left");
        self.events.push_back(ServerEvent::PeerLeft { peer, reason });
        self.apply_abuse_ban(abuse_ban);
        true
    }

    /// Counts a removal for abuse of the sealed peer at `addr` against its address block
    /// (ADR-16173) and returns the ban it earned, if any. Other reasons, and addresses that many
    /// clients share (a relay's, or the in-process side of the socket), are never struck.
    fn strike_for_abuse(&mut self, addr: SocketAddr, reason: DisconnectReason) -> Option<AbuseBan> {
        if !matches!(
            reason,
            DisconnectReason::Flood | DisconnectReason::MalformedPacket | DisconnectReason::ProtocolError
        ) || self.is_shared_source(addr.ip())
        {
            return None;
        }
        let strike = self.abuse.strike(&self.config.abuse, addr.ip(), self.now_ms);
        self.totals.abuse_strikes += 1;
        tracing::info!(
            target: "regia_net",
            %addr,
            reason = reason.as_str(),
            strikes = strike.strikes,
            "abuse strike"
        );
        strike.ban_s.map(|ban_s| AbuseBan {
            addr,
            block: strike.block,
            reason,
            ban_s,
        })
    }

    /// Announces the ban a strike earned ([`ServerEvent::AbuseBanned`]) after the struck peer's own
    /// removal was reported, and removes the block's other peers. The strike table holds the ban.
    fn apply_abuse_ban(&mut self, ban: Option<AbuseBan>) {
        let Some(ban) = ban else {
            return;
        };
        self.totals.abuse_bans += 1;
        tracing::warn!(
            target: "regia_net",
            addr = %ban.addr,
            reason = ban.reason.as_str(),
            ban_s = ban.ban_s,
            "address block banned for repeated abuse"
        );
        self.events.push_back(ServerEvent::AbuseBanned {
            addr: ban.addr,
            block: ban.block,
            reason: ban.reason,
            ban_s: ban.ban_s,
        });
        self.drop_banned_block(ban.addr.ip());
    }

    /// Address blocks the abuse policy's strike table holds (ADR-16173), forgotten ones it has not
    /// needed to drop yet included. `net.status` reports the strikes and bans as
    /// `totals.abuse_strikes` and `totals.abuse_bans`.
    pub fn abuse_blocks(&self) -> usize {
        self.abuse.len()
    }

    /// The abuse policy's bans in force now (ADR-16173), in address order: each block and the
    /// seconds its ban still lasts, rounded up. They are not in the host's ban list
    /// ([`Session::bans`]).
    pub fn abuse_bans(&self) -> Vec<(AddrBlock, u64)> {
        self.abuse
            .banned(self.now_ms)
            .map(|(block, ms)| (block, ms.div_ceil(1_000)))
            .collect()
    }

    /// Ends a dormant player's hold now (ADR-10088): its id and slot are freed, its ticket
    /// resumes nothing any more, and it leaves with [`ServerEvent::PeerLeft`] (`timeout`); not
    /// counted in `dormant_expired`. For a layer above that keeps its own record of who may come
    /// back (the session's grace slot) and holds none for this player. False when `peer` is not
    /// dormant.
    pub fn forget_dormant(&mut self, peer: PeerId) -> bool {
        let Some(held) = self.dormant.remove(&peer) else {
            return false;
        };
        self.release_hold_claim(peer);
        self.adopted.remove(&peer);
        self.end_store_ticket(held.store_ticket.as_deref());
        self.session.release(peer);
        tracing::info!(target: "regia_net", %peer, "dormant peer forgotten: nothing above holds it");
        self.events.push_back(ServerEvent::PeerLeft {
            peer,
            reason: DisconnectReason::Timeout,
        });
        true
    }

    /// Ends a dormant peer's hold: its id and slot are freed and it leaves with `reason`.
    fn end_dormancy(&mut self, peer: PeerId, reason: DisconnectReason) {
        let Some(held) = self.dormant.remove(&peer) else {
            return;
        };
        self.release_hold_claim(peer);
        self.adopted.remove(&peer);
        self.end_store_ticket(held.store_ticket.as_deref());
        self.session.release(peer);
        if reason == DisconnectReason::Timeout {
            self.totals.dormant_expired += 1;
        }
        tracing::info!(target: "regia_net", %peer, reason = reason.as_str(), "dormant peer left");
        self.events.push_back(ServerEvent::PeerLeft { peer, reason });
    }

    /// Spends, uncounted, the held slot `peer` claimed and never confirmed (ADR-8883): the peer is
    /// gone, so the slot it stood for is free.
    fn release_hold_claim(&mut self, peer: PeerId) {
        if let Some(ticket) = self.hold_claims.remove(&peer) {
            self.address_holds.take(&ticket);
        }
    }

    /// Ends the store session the hook opened for `ticket`, if any.
    fn end_store_ticket(&self, ticket: Option<&[u8]>) {
        if let Some(ticket) = ticket
            && let Some(hook) = &self.ticket_check
        {
            hook.end_ticket(ticket);
        }
    }

    /// Ends a resumed peer's earlier store session once a new join replaced it. Nothing to end
    /// when the new join carried the same ticket: that session is now the new connection's.
    fn end_replaced_store_ticket(&self, old: Option<Vec<u8>>, new: Option<&[u8]>) {
        if let Some(old) = old
            && Some(old.as_slice()) != new
        {
            self.end_store_ticket(Some(&old));
        }
    }

    /// Dormant players (spec 120 § 10.3) and the server clock at which each one's grace ends.
    /// Before the first service the deadlines are relative to the start of service.
    pub fn dormant_peers(&self) -> impl Iterator<Item = (PeerId, u64)> + '_ {
        self.dormant.iter().map(|(p, d)| (*p, d.until_ms))
    }

    /// Host migration (spec 120 § 10.5, ADR-8901): holds `peer` as a dormant player of this server
    /// with `ticket`, as if it had timed out here, so the client that presents the ticket in its
    /// join comes back under the same `PeerId` ([`ServerEvent::PeerResumed`]). A promoted
    /// successor calls it for every player of the lost host before the first `receive`; the hold
    /// ends like any dormant peer's, after [`ServerConfig::resume_grace_ms`]
    /// ([`ServerEvent::PeerLeft`] with `Timeout`). No event is raised for the adoption itself.
    /// Holds created before service get one full grace from the first `receive`, `flush` or
    /// `release_spread`, or from zero if simulation advanced first. Setting the initial tick
    /// alone does not start this clock. Later adoptions use [`Self::clock_ms`].
    pub fn adopt_dormant(
        &mut self,
        peer: PeerId,
        ticket: [u8; RESUME_TICKET_BYTES],
    ) -> Result<(), AdoptError> {
        self.adopt_dormant_as(peer, ticket, PeerRole::Player)
    }

    /// [`Self::adopt_dormant`] for a peer of `role` (N-27, ADR-11576): a spectator of the lost
    ///
    /// The lost host already checked the player's password, so on a sealed link its ticket is
    /// enough here, even when [`ServerConfig::password`] differs from the one the client knows.
    /// host is held against [`ServerConfig::max_spectators`], and its resume comes back as a
    /// spectator with this server's delay, whatever role its join asks for.
    pub fn adopt_dormant_as(
        &mut self,
        peer: PeerId,
        ticket: [u8; RESUME_TICKET_BYTES],
        role: PeerRole,
    ) -> Result<(), AdoptError> {
        if self.closed {
            return Err(AdoptError::Closed);
        }
        if self.config.resume_grace_ms == 0 {
            return Err(AdoptError::ResumeOff);
        }
        if peer == PeerId::SERVER {
            return Err(AdoptError::ServerId);
        }
        if ticket.iter().all(|b| *b == 0) {
            return Err(AdoptError::ZeroTicket);
        }
        if self.conns.contains_key(&peer)
            || self.dormant.contains_key(&peer)
            || self.session.peer(peer).is_some()
            || self.session.reserved().any(|held| held == peer)
        {
            return Err(AdoptError::IdInUse);
        }
        if self.ticket_owner(&ticket).is_some() {
            return Err(AdoptError::TicketInUse);
        }
        self.session.reserve_as(peer, role);
        self.adopted.insert(peer);
        self.dormant.insert(
            peer,
            Dormant {
                ticket,
                // Adopted from the lost host: no address on this server holds a slot for it
                // (ADR-8733), no resume epoch has been used here (ADR-8858 A2), and the player was
                // last seen through the lost host, so a resume reports the change back from
                // `Interrupted` (ADR-8889, ADR-10076).
                ip: None,
                store_ticket: None,
                retry_tickets: UnconfirmedTokens::default(),
                epochs: ResumeEpochs::default(),
                until_ms: self.now_ms.saturating_add(self.config.resume_grace_ms),
                grade: LinkGrade::Interrupted,
                role,
            },
        );
        self.totals.dormant += 1;
        tracing::info!(target: "regia_net", %peer, "peer adopted dormant: held for a resume after a host migration");
        Ok(())
    }

    /// Host migration (spec 120 § 10.5, ADR-8901): keeps `peer` for this server's own player (a
    /// promoted successor keeps the `PeerId` it had as a client). The id is never issued to a
    /// join and its slot counts as taken. False when the id is the server's, in use or already
    /// kept.
    pub fn keep_peer_id(&mut self, peer: PeerId) -> bool {
        if peer == PeerId::SERVER
            || self.conns.contains_key(&peer)
            || self.dormant.contains_key(&peer)
            || self.session.peer(peer).is_some()
            || self.session.reserved().any(|held| held == peer)
        {
            return false;
        }
        self.session.reserve(peer);
        true
    }

    /// Host migration (spec 120 § 10.5, ADR-8901): moves a server that has simulated nothing yet
    /// to `tick`, so the next [`Self::advance_tick`] simulates `tick` and the clients' tick sync
    /// carries on from the lost host's timeline. False (and nothing changes) once a tick was
    /// advanced.
    pub fn start_at_tick(&mut self, tick: u64) -> bool {
        if self.driver.tick() != 0 {
            return false;
        }
        self.driver.resume_at(tick);
        true
    }

    /// Moves the authoritative tick `n` ticks on without simulating them, and tells every client
    /// to re-anchor its tick estimate on its next tick sync instead of filtering toward the new
    /// tick (ADR-14597). For a host whose simulation stalled (a hitch, a debugger, a long load)
    /// and that would rather drop the lost ticks than run them all: the next
    /// [`Self::advance_tick`] simulates the old tick plus `n`, inputs buffered for the skipped
    /// ticks are dropped, and the skipped ticks do not count as missed inputs. `0` moves nothing
    /// and still re-anchors the clients, for a host whose tick stood still while wall time ran.
    ///
    /// Tick syncs carry the timeline number this bumps after their clock stamp, from the first
    /// skip on. A client that reads it re-anchors when it changes; a wire-7 client that predates
    /// it ignores the byte, stays connected and filters toward the new tick as before (forward
    /// at once past 8 ticks, backward at 5 % of its clock). Returns the tick the next
    /// [`Self::advance_tick`] simulates.
    pub fn skip_ticks(&mut self, n: u64) -> u64 {
        let tick = self.driver.tick().saturating_add(n);
        self.driver.resume_at(tick);
        self.timeline = Some(self.timeline.map_or(1, |t| t.wrapping_add(1)));
        // Every peer gets the new timeline on the next flush, not one sync interval later.
        for pc in self.conns.values_mut() {
            pc.last_sync_ms = None;
            pc.last_sync_tick = None;
            pc.slow_syncs = 0;
        }
        tracing::info!(target: "regia_net", skipped = n, tick, "server skipped ticks");
        tick
    }

    /// The tick timeline's number: `None` before the first [`Self::skip_ticks`], then bumped
    /// (wrapping) by each one.
    pub fn tick_timeline(&self) -> Option<u8> {
        self.timeline
    }

    /// The peer a resume ticket belongs to: a dormant one, or a connected one (a takeover), and
    /// whether it matched an unconfirmed resume's older ticket (a retry after a lost accept,
    /// ADR-8535) rather than the newest one.
    fn ticket_owner(&self, ticket: &[u8; RESUME_TICKET_BYTES]) -> Option<(PeerId, bool)> {
        if self.config.resume_grace_ms == 0 || ticket.iter().all(|b| *b == 0) {
            return None;
        }
        // Every entry is compared, so the time taken does not say which one matched.
        let now = self.now_ms;
        let mut found = None;
        let held = self
            .dormant
            .iter()
            .map(|(peer, d)| (*peer, &d.ticket, &d.retry_tickets))
            .chain(
                self.conns
                    .iter()
                    .map(|(peer, pc)| (*peer, &pc.ticket, &pc.retry_tickets)),
            );
        for (peer, newest, retry) in held {
            if constant_time_eq(newest, ticket) {
                found = Some((peer, false));
            }
            if retry.matches(ticket, now) {
                found = Some((peer, true));
            }
        }
        found
    }

    /// The per-address cap at join (`ServerConfig::max_peers_per_ip`, ADR-3283 as amended by
    /// ADR-8733). `resume` is the peer a ticket brings back, `held` the block of the hold a ticket
    /// of a player that left on purpose names. A player coming back to its own block uses the slot
    /// it held (or holds, in a live takeover) and is never refused. Any other join counts the
    /// block's live peers, the resumed peer excluded; a fresh one also counts the block's held
    /// slots (`address_hold::fresh_join_refused`). A resume from another block moves a peer, not
    /// a new one, so only the live count binds it, as before.
    fn per_address_refuses(&self, ip: IpAddr, resume: Option<PeerId>, held: Option<IpAddr>) -> bool {
        let cap = self.config.max_peers_per_ip;
        if cap == 0 || self.is_shared_source(ip) {
            return false;
        }
        if held.is_some_and(|h| same_block(h, ip)) {
            return false;
        }
        if let Some(target) = resume {
            let own = match self.session.peer(target) {
                Some(p) => Some(p.addr.ip()),
                None => self.dormant.get(&target).and_then(|d| d.ip),
            };
            if own.is_some_and(|o| same_block(o, ip)) {
                return false;
            }
        }
        let live = self
            .session
            .peers()
            .filter(|p| Some(p.id) != resume && same_block(p.addr.ip(), ip))
            .count();
        if resume.is_some() {
            return live >= cap;
        }
        let held = self
            .dormant
            .values()
            .filter(|d| d.ip.is_some_and(|o| same_block(o, ip)))
            .count()
            + self.address_holds.held_in_block(ip);
        crate::address_hold::fresh_join_refused(live, held, cap)
    }

    fn mint_ticket(&mut self, peer: PeerId) -> [u8; RESUME_TICKET_BYTES] {
        if self.config.resume_grace_ms == 0 {
            return [0; RESUME_TICKET_BYTES];
        }
        self.ticket_counter += 1;
        self.minter.derive_ticket(u64::from(peer.0), self.ticket_counter)
    }

    /// The resumption ticket of a sealed accept and its epoch (wire 6, ADR-8858 B2). No ticket
    /// (and epoch 0) on a plain link, which has no PSK, when the server keeps no dormant peers,
    /// or when the peer's epoch counter is used up.
    fn mint_resumption(
        &mut self,
        peer: PeerId,
        from: SocketAddr,
        resume_id: [u8; RESUME_TICKET_BYTES],
        psk: Option<[u8; 32]>,
        epochs: &mut ResumeEpochs,
        build: &str,
    ) -> (Option<[u8; RESUMPTION_TICKET_BYTES]>, u32) {
        let Some(psk) = psk.filter(|_| self.config.resume_grace_ms > 0) else {
            return (None, 0);
        };
        let Some(epoch) = epochs.mint() else {
            return (None, 0);
        };
        let claims = TicketClaims {
            peer: peer.0,
            epoch,
            psk,
            block: crate::addr_block::AddrBlock::of(from.ip()).key_bytes(),
            issued_ms: self.now_ms,
            expires_ms: self.now_ms.saturating_add(self.config.resume_grace_ms),
            protocol_id: self.protocol_id,
            build_hash: crypto::build_hash(build),
            password_verified: !self.gate.is_open(),
            resume_id,
        };
        (self.ticket_keys.seal(&claims, self.now_ms).ok(), epoch)
    }

    /// The keys that seal this server's resumption tickets (wire 6, ADR-8858): opens a ticket a
    /// client presents, for the resume admission and for tests.
    pub fn ticket_keys(&self) -> &TicketKeys {
        &self.ticket_keys
    }

    /// The resume epochs of a live or dormant peer (ADR-8858 A2).
    pub fn resume_epochs(&self, peer: PeerId) -> Option<ResumeEpochs> {
        self.conns
            .get(&peer)
            .map(|pc| pc.epochs)
            .or_else(|| self.dormant.get(&peer).map(|d| d.epochs))
    }

    /// Why the last `ResumeInit` that was not resumed was refused, `None` before the first: to
    /// the full handshake, to a `ResumeRetry`, or with no answer. Also set by a resume refused at
    /// its key confirmation.
    pub fn last_resume_refusal(&self) -> Option<ResumeRefusal> {
        self.last_resume_refusal
    }

    /// How many resumes were refused for `why` (the counts behind `NetStatus::resume_refusals`).
    pub fn resume_refusals(&self, why: ResumeRefusal) -> u64 {
        self.resume_refusals[why.index()]
    }

    /// Answered resume flights waiting for their key confirmation, over every ticket (ADR-8858
    /// A1): none of them is a peer yet.
    pub fn pending_resumes(&self) -> usize {
        self.resumes.pending_total()
    }

    /// Writes a peer's resume epochs back after a flight minted the next one.
    fn set_resume_epochs(&mut self, peer: PeerId, epochs: ResumeEpochs) {
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.epochs = epochs;
        } else if let Some(d) = self.dormant.get_mut(&peer) {
            d.epochs = epochs;
        }
    }

    fn note_resume_refusal(&mut self, why: ResumeRefusal) {
        self.last_resume_refusal = Some(why);
        self.resume_refusals[why.index()] += 1;
    }

    fn emit(&mut self, bytes: Vec<u8>, dest: SocketAddr) {
        for (bytes, dest) in self.conditioner.process(bytes, dest, self.now_ms) {
            self.write_socket(&bytes, dest);
        }
    }

    fn write_socket(&mut self, bytes: &[u8], dest: SocketAddr) {
        match self.socket.send_to(bytes, dest) {
            Ok(()) => self.totals.datagrams_out += 1,
            Err(e) => {
                self.totals.socket_errors += 1;
                self.totals.socket_drops += 1;
                tracing::debug!(error = %e, %dest, "regia_net server send error");
            }
        }
    }

    fn deny(&mut self, addr: SocketAddr, client_nonce: u64, reason: DenyReason, detail: &str) {
        self.totals.denied += 1;
        tracing::info!(target: "regia_net", %addr, reason = reason.as_str(), detail, "join denied");
        let deny = Deny {
            client_nonce,
            reason,
            detail: detail.to_owned(),
        };
        self.emit(deny.to_datagram(), addr);
    }

    /// Refuses a request of another protocol id (ADR-7985). The detail names both sides' versions
    /// and which one is older, from the client's side, so a build that predates stamps still shows
    /// the player what to do; a client that sent a stamp also gets the server's stamp after it.
    /// A plaintext `Deny` answering a valid cookie (ADR-8764). An answer of this second that the
    /// cookie just proved gives its slot of the pre-proof cap to this `Deny`; otherwise (a
    /// replayed cookie, or an answer of the last second) the `Deny` is a fresh pre-proof answer
    /// and passes the cap like one, or is shed without a packet.
    fn deny_after_proof(
        &mut self,
        proved: Option<crate::answer_share::Proved>,
        addr: SocketAddr,
        client_nonce: u64,
        reason: DenyReason,
        detail: &str,
    ) {
        if proved != Some(crate::answer_share::Proved::ThisSecond)
            && !self.answer_governor.try_admit(addr.ip(), self.now_ms)
        {
            self.totals.pre_proof_shed += 1;
            return;
        }
        self.deny(addr, client_nonce, reason, detail);
    }

    fn deny_version_mismatch(
        &mut self,
        addr: SocketAddr,
        client_nonce: u64,
        client: Option<VersionStamp>,
        client_ext: Option<VersionExtension>,
    ) {
        let stamped = client.is_some();
        // A client that sent an extension gets the typed reason in the server's (ADR-16185).
        let refusal = match (&client, &client_ext) {
            (Some(stamp), Some(ext)) => Some(crate::build_check::classify(
                stamp,
                ext,
                self.probe.stamp(),
                &self.version_extension(None),
            )),
            _ => None,
        };
        let report = VersionMismatchReport::new(client, Some(self.probe.stamp().clone()));
        self.totals.denied += 1;
        self.last_refusal = Some(refusal.unwrap_or_else(|| RefusalReason::from_side(report.side)));
        tracing::info!(
            target: "regia_net",
            %addr,
            reason = DenyReason::ProtocolMismatch.as_str(),
            side = report.side.as_str(),
            refusal = refusal.map_or("", RefusalReason::as_str),
            detail = report.message.as_str(),
            "join denied"
        );
        let deny = Deny {
            client_nonce,
            reason: DenyReason::ProtocolMismatch,
            detail: report.message.clone(),
        };
        let bytes = match (stamped, refusal) {
            (true, Some(refusal)) => {
                deny.to_datagram_extended(self.probe.stamp(), &self.version_extension(Some(refusal)))
            }
            (true, None) => deny.to_datagram_with_stamp(self.probe.stamp()),
            (false, _) => deny.to_datagram(),
        };
        self.version_mismatch = Some(report);
        self.emit(bytes, addr);
    }

    fn handle_datagram(&mut self, datagram: &[u8], from: SocketAddr) {
        if self.preparing_handoff
            && !matches!(
                split_datagram(datagram),
                Some((PacketKind::ConnectRequest | PacketKind::KeyInit, _))
            )
        {
            return;
        }
        // The plaintext version probe (spec 120 § 12.2): answered before any other parsing, never
        // larger than the request, limited per source prefix and by the global pre-proof cap.
        if is_probe_request(datagram) {
            if let Some(answer) = self.probe.answer(datagram, from, self.now_ms) {
                if self.answer_governor.try_admit(from.ip(), self.now_ms) {
                    self.emit(answer, from);
                } else {
                    self.totals.pre_proof_shed += 1;
                }
            }
            return;
        }
        let Some((kind, body)) = split_datagram(datagram) else {
            self.totals.foreign += 1;
            return;
        };
        // No per-source budget is charged here (ADR-3283): a `ConnectRequest`'s source
        // is unproved, so charging it would let anyone forging a victim's address spend the
        // victim's budget. Answering costs one keyed hash and a reply no larger than the padded
        // request, and the answers are capped server-globally (ADR-4936,
        // `pre_proof_answers_per_s`), not per source; the per-address budget is charged on the
        // packets that bring the cookie back.
        match kind {
            PacketKind::ConnectRequest
            | PacketKind::ChallengeResponse
            | PacketKind::KeyInit
            | PacketKind::ResumeInit
                if !self.take_unattributed(from) => {}
            PacketKind::ResumeInit => self.on_resume_init(body, from),
            PacketKind::ConnectRequest => self.on_connect_request(body, from),
            PacketKind::ChallengeResponse => self.on_challenge_response(body, from),
            PacketKind::KeyInit => self.on_key_init(body, from),
            PacketKind::Sealed => self.on_sealed(body, from),
            PacketKind::Payload => self.on_payload(body, from),
            PacketKind::Disconnect => self.on_disconnect(body, from),
            PacketKind::Challenge
            | PacketKind::Accept
            | PacketKind::Deny
            | PacketKind::KeyReply
            | PacketKind::ResumeReply
            | PacketKind::ResumeRetry => {
                self.totals.malformed += 1;
            }
        }
    }

    /// `ResumeInit` (wire 6): the first flight of a one-round-trip resume (spec 120 § 10.3;
    /// ADR-8733 (3) as amended by ADR-8858; ADR-8902). Cheapest check first, and nothing here
    /// admits anyone: a flight that passes every check leaves a pending resume and is answered
    /// `ResumeReply`; the peer is admitted by [`Self::on_resume_confirm`], when the first sealed
    /// record under the new keys shows the sender holds the flight's ephemeral key.
    ///
    /// In order: the ticket opens under this server's keys (one AEAD, no state); the source is
    /// inside the ticket's address block, or brought the cookie of a `ResumeRetry`; a
    /// byte-identical copy of a pending flight gets its stored reply and costs nothing else (A4);
    /// message 1 opens under the ticket's PSK (one AEAD; a failure gets no answer); the hello
    /// and the ticket agree with this server; the ticket still names a peer, by its epoch (A2),
    /// or a held slot; the flight's number is above every one seen with this ticket (A3); the
    /// handshake budgets admit it, once per distinct flight; and only then the curve work (`ee`).
    fn on_resume_init(&mut self, body: &[u8], from: SocketAddr) {
        let Ok(init) = ResumeInit::decode(body) else {
            self.totals.malformed += 1;
            return;
        };
        self.totals.resume_inits += 1;
        let stamp = ResumeInit::stamp_of(body);
        let capable = body.ends_with(&crate::presentation::MARKER);
        if init.protocol_id != self.protocol_id {
            // Another build: the request's `protocol_mismatch` deny, with the version stamp.
            self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Protocol);
            return;
        }
        if self.closed
            || self.config.resume_grace_ms == 0
            || self.identity.is_none()
            || init.crypto_version != CRYPTO_VERSION
        {
            self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Unavailable);
            return;
        }
        let claims = match self.ticket_keys.open(&init.ticket, self.now_ms) {
            Ok(claims) => claims,
            Err(why) => {
                self.refuse_resume(&init, stamp, from, capable, why);
                return;
            }
        };
        // The address. A source inside the ticket's block needs no cookie: the ticket was minted
        // to an address this server had proved (the address token of RFC 9000 § 8.1.3). Any other
        // source proves itself with the cookie of a `ResumeRetry` first.
        if !claims.in_block(from.ip()) {
            let cookie = init.cookie.filter(|cookie| {
                self.minter
                    .verify(from, init.client_nonce, cookie, self.now_ms)
                    .is_some()
            });
            if cookie.is_none() {
                self.retry_resume(&init, from);
                return;
            }
            // The cookie proves the exact answer that carried it, once (ADR-8764).
            if let Some(proved) = self
                .answer_governor
                .take_proved(from, init.client_nonce, self.now_ms)
            {
                self.answer_governor.refund_proved(from.ip(), proved, self.now_ms);
            }
        }
        if self.is_ip_banned(from.ip()) {
            // The full handshake says `banned` once its cookie proved the address.
            self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Unavailable);
            return;
        }
        // A4: a lost reply. The stored bytes cost no key work and no handshake charge; they are
        // drawn from the pre-proof answer budget, like a `Challenge`.
        let id = ticket_id(&init.ticket);
        if let Some(reply) = self.resumes.replay(&id, &init.noise) {
            let reply = reply.to_vec();
            if self.answer_governor.try_admit(from.ip(), self.now_ms) {
                self.totals.resume_replays += 1;
                self.emit(reply, from);
            } else {
                self.totals.pre_proof_shed += 1;
            }
            return;
        }
        let responder = match ResumeResponder::open(
            &claims.psk,
            self.protocol_id,
            init.client_nonce,
            init.crypto_version,
            &init.ticket,
            &init.noise,
        ) {
            Ok(responder) => responder,
            Err(ResumeRefusal::Psk) => {
                // Not the PSK's holder: no answer (A6).
                self.totals.auth_failed += 1;
                self.drop_resume(from, ResumeRefusal::Psk);
                return;
            }
            Err(why) => {
                self.refuse_resume(&init, stamp, from, capable, why);
                return;
            }
        };
        let hello = responder.hello().clone();
        if let Err(why) = self.check_resume_hello(&claims, &hello) {
            self.refuse_resume(&init, stamp, from, capable, why);
            return;
        }
        let target = match self.resume_target(&claims, from) {
            Ok(target) => target,
            Err(why) => {
                self.refuse_resume(&init, stamp, from, capable, why);
                return;
            }
        };
        if !self.resume_admitted_by_password(target, &claims) {
            self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Unavailable);
            return;
        }
        // A3: flights are ordered by the client's own count, never by arrival.
        match self.resumes.classify(&id, hello.flight, self.now_ms) {
            Flight::New => {}
            Flight::Stale => {
                self.drop_resume(from, ResumeRefusal::StaleFlight);
                return;
            }
            Flight::Busy => {
                self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Busy);
                return;
            }
        }
        // A distinct flight of the PSK's holder: the handshake budgets are charged now, once,
        // before the curve work (ADR-3283 (1), ADR-8858 A4).
        let relay = self.is_shared_source(from.ip());
        if (!relay
            && !(self.key_exchanges.admit(from.ip(), self.now_ms)
                && self.joins.admit(from.ip(), self.now_ms)))
            || !self.key_governor.try_admit(self.now_ms)
        {
            self.totals.handshakes_refused += 1;
            self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Busy);
            return;
        }
        let target = match target {
            // The id the returning player joins under is fixed now, because the accept names it;
            // no slot is taken and no peer exists until the confirmation.
            ResumeTarget::HeldSlot(_) => match self.session.issue_id() {
                Some(id) => ResumeTarget::HeldSlot(id),
                None => {
                    self.refuse_resume(&init, stamp, from, capable, ResumeRefusal::Busy);
                    return;
                }
            },
            peer => peer,
        };
        let mut session_token = 0;
        for _ in 0..8 {
            self.token_counter += 1;
            session_token = self
                .minter
                .derive_u32(u64::from(u32::MAX), self.token_counter)
                .max(1);
            if !self.tokens.contains_key(&session_token) && !self.resumes.has_token(session_token) {
                break;
            }
        }
        // A resume is never deferred (its flight is already charged), but its curve work counts
        // toward the receive's budget, so `KeyInit`s behind it wait.
        self.key_exchanges_this_receive += 1;
        let (mut link, noise) = match responder.reply(session_token) {
            Ok(done) => done,
            Err(e) => {
                self.totals.auth_failed += 1;
                tracing::debug!(target: "regia_net", %from, error = %e, "resume reply failed");
                return;
            }
        };
        link.set_rekey_policy(self.config.rekey);
        self.totals.handshakes += 1;
        // The accept: a new 16-byte ticket and a new resumption ticket of the peer's next epoch
        // (A2), sealed under the new link (A7). Minting retires nothing: the ticket the flight
        // presented stays good until the confirmation.
        let peer = target.peer();
        let mut epochs = match target {
            ResumeTarget::Peer(peer) => self.resume_epochs(peer).unwrap_or_default(),
            ResumeTarget::HeldSlot(_) => ResumeEpochs::default(),
        };
        let ticket = self.mint_ticket(peer);
        let psk = Some(*link.resume_psk());
        let (resumption, accept_epoch) =
            self.mint_resumption(peer, from, ticket, psk, &mut epochs, &hello.build);
        if let ResumeTarget::Peer(peer) = target {
            self.set_resume_epochs(peer, epochs);
        }
        let role = match target {
            ResumeTarget::Peer(peer) => self.held_role(peer).unwrap_or(hello.role),
            ResumeTarget::HeldSlot(_) => hello.role,
        };
        let accept = Accept {
            client_nonce: init.client_nonce,
            session_token,
            peer_id: u16::try_from(peer.0).unwrap_or(u16::MAX),
            tick_rate_hz: self.config.tick_rate_hz.min(u32::from(u16::MAX)) as u16,
            server_tick: self.tick_for(role),
            resume_ticket: ticket,
            resumption,
            class: self.class_for(role),
        };
        let reply = link
            .seal(SealedKind::Accept, &accept.to_body())
            .ok()
            .and_then(|accept| {
                ResumeReply {
                    client_nonce: init.client_nonce,
                    noise,
                    accept,
                }
                .to_datagram()
                .ok()
            });
        let Some(reply) = reply else {
            self.totals.auth_failed += 1;
            return;
        };
        self.totals.sealed_out += 1;
        let pending = PendingResume {
            presentation_capable: capable,
            flight: hello.flight,
            noise: init.noise,
            reply: reply.clone(),
            link,
            client_nonce: init.client_nonce,
            from,
            claims,
            join: hello.into_join_token(claims.resume_id),
            target,
            ticket,
            resumption,
            accept_epoch,
            epochs,
            created_ms: self.now_ms,
        };
        if self.resumes.insert(id, claims.expires_ms, pending).is_some() {
            // The client made a newer flight: the older one of the two it had pending is given up.
            self.totals.resume_lapsed += 1;
        }
        tracing::debug!(target: "regia_net", %from, %peer, "resume answered: waiting for key confirmation");
        self.emit(reply, from);
    }

    /// What the hello and the ticket must agree on with this server before a resume is answered.
    fn check_resume_hello(
        &self,
        claims: &TicketClaims,
        hello: &crypto::ResumeHello,
    ) -> Result<(), ResumeRefusal> {
        claims.check_protocol(self.protocol_id, &hello.build)?;
        if !crate::build_check::build_admitted(
            &self.config.build,
            &self.config.compatible_builds,
            &hello.build,
        ) {
            // The full handshake names both builds in its deny.
            return Err(ResumeRefusal::Protocol);
        }
        // The full handshake's `invalid_join` deny carries the reason.
        let join = G::JoinData::from_bytes(&hello.join_data).map_err(|_| ResumeRefusal::Malformed)?;
        G::validate_join(&join).map_err(|_| ResumeRefusal::Malformed)?;
        self.check_display_name(&hello.name)
            .map_err(|_| ResumeRefusal::Malformed)
    }

    /// A validated live/dormant peer retains admission across password changes (ADR-10915).
    /// A held-slot return creates a new peer and keeps the existing password-proof rule.
    fn resume_admitted_by_password(&self, target: ResumeTarget, claims: &TicketClaims) -> bool {
        matches!(target, ResumeTarget::Peer(_)) || self.gate.is_open() || claims.password_verified
    }

    /// Who a ticket still names (ADR-8858 A2): its dormant or live peer, while the ticket's epoch
    /// is inside the peer's window, or the held slot of a player that left on purpose, from that
    /// slot's own block.
    fn resume_target(
        &mut self,
        claims: &TicketClaims,
        from: SocketAddr,
    ) -> Result<ResumeTarget, ResumeRefusal> {
        match self.ticket_owner(&claims.resume_id) {
            Some((peer, _)) if peer.0 == claims.peer => {
                self.resume_epochs(peer)
                    .ok_or(ResumeRefusal::NoPeer)?
                    .check(claims.epoch)?;
                Ok(ResumeTarget::Peer(peer))
            }
            Some(_) => Err(ResumeRefusal::NoPeer),
            None => {
                self.address_holds.expire(self.now_ms);
                let held = self
                    .address_holds
                    .find(&claims.resume_id)
                    .is_some_and(|held| same_block(held, from.ip()));
                if held {
                    // The id is issued when the flight is answered.
                    return Ok(ResumeTarget::HeldSlot(PeerId(0)));
                }
                // A peer that confirmed a newer accept made this ticket single use.
                let spent = self
                    .resume_epochs(PeerId(claims.peer))
                    .is_some_and(|epochs| epochs.check(claims.epoch).is_err());
                Err(if spent {
                    ResumeRefusal::Epoch
                } else {
                    ResumeRefusal::NoPeer
                })
            }
        }
    }

    /// Refuses a resume to the full handshake (ADR-8858 A6): the flight is answered as the
    /// `ConnectRequest` it stands in for, with a `Challenge` for the same nonce (or that
    /// request's deny: closing, another protocol id). Never larger than the padded flight, and
    /// drawn from the pre-proof answer budget like any challenge.
    fn refuse_resume(
        &mut self,
        init: &ResumeInit,
        stamp: Option<VersionStamp>,
        from: SocketAddr,
        capable: bool,
        why: ResumeRefusal,
    ) {
        self.totals.resume_fallbacks += 1;
        self.note_resume_refusal(why);
        tracing::debug!(target: "regia_net", %from, reason = why.as_str(), "resume refused: full handshake");
        self.answer_connect(init.as_connect_request(), stamp, None, from, capable);
    }

    /// A flight that gets no answer (ADR-8858 A3, A6): message 1 did not open under the PSK, or
    /// its number is an older flight's.
    fn drop_resume(&mut self, from: SocketAddr, why: ResumeRefusal) {
        self.note_resume_refusal(why);
        tracing::debug!(target: "regia_net", %from, reason = why.as_str(), "resume dropped: no answer");
    }

    /// Asks a flight from outside its ticket's address block to come again with a cookie
    /// (ADR-8858 A6): `ResumeRetry`, 29 bytes, from the pre-proof answer budget.
    fn retry_resume(&mut self, init: &ResumeInit, from: SocketAddr) {
        self.note_resume_refusal(ResumeRefusal::OtherBlock);
        if !self
            .answer_governor
            .try_admit_answer(from, init.client_nonce, self.now_ms)
        {
            self.totals.pre_proof_shed += 1;
            return;
        }
        let retry = ResumeRetry {
            client_nonce: init.client_nonce,
            cookie: self.minter.cookie(from, init.client_nonce, self.now_ms),
        };
        self.emit(retry.to_datagram(), from);
    }

    /// The first sealed record under a pending resume's keys (ADR-8858 A1): only the holder of
    /// that flight's ephemeral key can seal it, so this is where the resume is admitted, by the
    /// rules every join passes ([`Self::admit`]): dormant or live takeover under the same peer
    /// id, or the held slot of a player that left on purpose. Before this, the flight changed
    /// nothing. A record that fails its tag changes nothing either. The record must come from
    /// the address the flight proved or from the ticket's own block.
    fn on_resume_confirm(&mut self, header: SealedHeader<'_>, from: SocketAddr) {
        let token = header.token;
        let Some(pending) = self.resumes.get_mut(token) else {
            return;
        };
        if from.ip().to_canonical() != pending.from.ip().to_canonical() && !pending.claims.in_block(from.ip())
        {
            self.totals.rebinds_refused += 1;
            return;
        }
        let Some((kind, plain)) = self.totals.note_open(pending.link.open(header)) else {
            return;
        };
        let Some((id, pending)) = self.resumes.take(token) else {
            return;
        };
        match kind {
            SealedKind::Payload => {}
            // The client connected and left at once: nothing to admit.
            SealedKind::Disconnect => {
                self.totals.resume_lapsed += 1;
                return;
            }
            SealedKind::Join | SealedKind::Accept | SealedKind::Deny => {
                self.totals.malformed += 1;
                self.totals.resume_lapsed += 1;
                return;
            }
        }
        let (peer, nonce, join) = (pending.target.peer(), pending.client_nonce, pending.join.clone());
        self.admit(
            from,
            nonce,
            join,
            [0; 16],
            pending.presentation_capable,
            JoinPath::Resume(Box::new(pending)),
        );
        if !self.conns.get(&peer).is_some_and(|pc| pc.token == token) {
            return; // Refused: `admit` said why on the pending link.
        }
        // The ticket's row leaves with its other pending flight (A5): the peer's epoch, or the
        // spent hold, has made the ticket dead.
        self.totals.resume_lapsed += self.resumes.confirmed(&id) as u64;
        self.totals.resumed_one_rtt += 1;
        tracing::info!(target: "regia_net", %peer, %from, "peer resumed in one round trip");
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.path.heard_primary(self.now_ms);
        }
        self.on_peer_record(peer, SealedKind::Payload, &plain, from);
    }

    /// The password challenge of an attempt, with the time its cookie was minted.
    fn password_challenge(
        &self,
        from: SocketAddr,
        client_nonce: u64,
        minted_ms: u64,
    ) -> Option<PasswordChallenge> {
        (!self.gate.is_open()).then(|| PasswordChallenge {
            salt: self.gate.salt(),
            nonce: self.minter.password_nonce(from, client_nonce, minted_ms),
        })
    }

    fn on_connect_request(&mut self, body: &[u8], from: SocketAddr) {
        let Ok(req) = ConnectRequest::decode(body) else {
            self.totals.malformed += 1;
            return;
        };
        self.answer_connect(
            req,
            ConnectRequest::stamp_of(body),
            ConnectRequest::extension_of(body),
            from,
            body.ends_with(&crate::presentation::MARKER),
        );
    }

    /// Answers a connect request, or the `ResumeInit` that stood in for one: a `Challenge`, or a
    /// deny.
    fn answer_connect(
        &mut self,
        req: ConnectRequest,
        stamp: Option<VersionStamp>,
        ext: Option<VersionExtension>,
        from: SocketAddr,
        capable: bool,
    ) {
        // The global pre-proof shed (ADR-4936): every answer below costs a keyed hash, a ban-list
        // scan and a send, and the source is unproved, so the cap is server-wide rather than
        // per-source (a per-source cap would be spendable by a forger). Over the cap
        // the request is dropped without an answer.
        if !self
            .answer_governor
            .try_admit_answer(from, req.client_nonce, self.now_ms)
        {
            self.totals.pre_proof_shed += 1;
            return;
        }
        if self.closed {
            self.deny(
                from,
                req.client_nonce,
                DenyReason::ShuttingDown,
                "server is closing",
            );
            return;
        }
        if req.protocol_id != self.protocol_id {
            self.deny_version_mismatch(from, req.client_nonce, stamp, ext);
            return;
        }
        // The run-time content check (ADR-7985): same protocol, other content in the stamp.
        if self.runtime_content.is_some()
            && let Some(client) = &stamp
            && client.content_hash != self.probe.stamp().content_hash
        {
            self.deny_version_mismatch(from, req.client_nonce, stamp, ext);
            return;
        }
        // The replicated-schema check (ADR-16185): same protocol and content, another schema.
        if let Some(ours) = self.schema_hash
            && let Some(client_ext) = ext
            && client_ext.schema_differs(&VersionExtension {
                schema_hash: ours,
                ..VersionExtension::default()
            })
        {
            self.deny_version_mismatch(from, req.client_nonce, stamp, ext);
            return;
        }
        // No ban check here (ADR-4936): it scans the whole ban list per padded request on a hot
        // path. A banned source is refused after its cookie proves the address, in `on_key_init`
        // and again at join admission.
        let crypto_version = match crypto::negotiate(
            self.config.crypto,
            self.identity.is_some(),
            from,
            req.crypto_version,
            req.crypto_required,
        ) {
            Negotiated::Sealed => CRYPTO_VERSION,
            Negotiated::Plain => PLAIN_VERSION,
            Negotiated::Refuse(reason) => {
                let detail = format!(
                    "server encryption is `{}`, suite {CRYPTO_VERSION}; client offered suite {}",
                    self.config.crypto.as_str(),
                    req.crypto_version
                );
                self.deny(from, req.client_nonce, reason, &detail);
                return;
            }
        };
        let cookie = self.minter.cookie(from, req.client_nonce, self.now_ms);
        let password = self.password_challenge(from, req.client_nonce, self.now_ms);
        let challenge = Challenge {
            client_nonce: req.client_nonce,
            cookie,
            password,
            crypto_version,
        };
        let mut packet = challenge.to_datagram();
        if capable {
            packet.extend_from_slice(&crate::presentation::MARKER);
        }
        self.emit(packet, from);
    }

    /// Refresh an unusable pre-key proof within the existing pre-proof answer budget.
    /// Never amplify the request, allocate a pending row, or charge proved-source budgets.
    fn refresh_challenge(&mut self, from: SocketAddr, nonce: u64, offered: u8, request_len: usize) {
        if self.closed {
            return;
        }
        let version =
            match crypto::negotiate(self.config.crypto, self.identity.is_some(), from, offered, false) {
                Negotiated::Sealed => CRYPTO_VERSION,
                Negotiated::Plain => PLAIN_VERSION,
                Negotiated::Refuse(_) => return,
            };
        if !self.answer_governor.try_admit_answer(from, nonce, self.now_ms) {
            self.totals.pre_proof_shed += 1;
            return;
        }
        let challenge = Challenge {
            client_nonce: nonce,
            cookie: self.minter.cookie(from, nonce, self.now_ms),
            password: self.password_challenge(from, nonce, self.now_ms),
            crypto_version: version,
        }
        .to_datagram();
        if challenge.len() > request_len {
            return;
        }
        self.emit(challenge, from);
    }

    /// `KeyInit`: the first message that costs curve work, so everything cheap comes first.
    fn on_key_init(&mut self, body: &[u8], from: SocketAddr) {
        let Ok(init) = KeyInit::decode(body) else {
            self.totals.malformed += 1;
            return;
        };
        let nonce = init.client_nonce;
        let Some(minted_ms) = self.minter.verify(from, nonce, &init.cookie, self.now_ms) else {
            // A stale cookie or a raced forged challenge cannot make progress. Return a
            // bounded fresh proof, without allocating pending state or doing curve work.
            self.totals.malformed += 1;
            self.refresh_challenge(from, nonce, init.version, body.len() + 5);
            return;
        };
        // The exact answer this cookie proves, at most once (ADR-8764): a replayed cookie proves
        // nothing, so it can neither refund nor fund a free `Deny`.
        let proved = self.answer_governor.take_proved(from, nonce, self.now_ms);
        if self.closed {
            self.deny_after_proof(proved, from, nonce, DenyReason::ShuttingDown, "server is closing");
            return;
        }
        if self.is_ip_banned(from.ip()) {
            self.deny_after_proof(proved, from, nonce, DenyReason::Banned, "banned");
            return;
        }
        let Some(identity) = self.identity.clone() else {
            self.deny_after_proof(
                proved,
                from,
                nonce,
                DenyReason::CryptoVersionMismatch,
                "this server does not encrypt",
            );
            return;
        };
        if init.version != CRYPTO_VERSION {
            let detail = format!("server runs suite {CRYPTO_VERSION}, client sent {}", init.version);
            self.deny_after_proof(proved, from, nonce, DenyReason::CryptoVersionMismatch, &detail);
            return;
        }
        // The address is proved: the answer that carried this cookie was no reflection, so its
        // prefix gets the token back (ADR-8718, ADR-8764).
        if let Some(proved) = proved {
            self.answer_governor.refund_proved(from.ip(), proved, self.now_ms);
        }
        if let Some(entry) = self.pending.get(from)
            && entry.client_nonce == nonce
        {
            if entry.first_message == init.noise {
                // Our reply was lost: the stored bytes cost no curve work, but they are an answer
                // like any other before the join, inside the same budget.
                if self.answer_governor.try_admit(from.ip(), self.now_ms) {
                    let reply = entry.reply.clone();
                    self.emit(reply, from);
                } else {
                    self.totals.pre_proof_shed += 1;
                }
            } else {
                // Do no more curve work on this cookie. A replaced challenge may have
                // stranded the client on a different share; refresh so it can restart.
                self.totals.handshakes_refused += 1;
                self.refresh_challenge(from, nonce, init.version, body.len() + 5);
            }
            return;
        }
        if let Some(peer) = self.session.peer_by_addr(from)
            && self.conns.get(&peer).is_some_and(|pc| pc.client_nonce == nonce)
        {
            return; // A late copy from an attempt that already joined.
        }
        // Over this receive's curve-work budget: the `KeyInit` waits for the next receive
        // before any limit is charged, so a join burst spreads over passes instead of
        // stretching one.
        if self.key_exchanges_this_receive >= MAX_KEY_EXCHANGES_PER_RECEIVE {
            self.defer_key_init(body, from);
            return;
        }
        // A block waiting out its password backoff gets no curve work and no answer; the
        // client's resends of this `KeyInit` get through once the wait ends (ADR-14597).
        if self.password_waiting(from.ip()) {
            self.totals.handshakes_refused += 1;
            return;
        }
        if !self.is_shared_source(from.ip()) && !self.key_exchanges.admit(from.ip(), self.now_ms) {
            self.totals.handshakes_refused += 1;
            return;
        }
        let shared = self.is_shared_source(from.ip());
        let room = if shared {
            self.pending.has_room_shared(from, self.now_ms)
        } else {
            self.pending.has_room(from, self.now_ms)
        };
        if room.is_err() || !self.key_governor.try_admit(self.now_ms) {
            self.totals.handshakes_refused += 1;
            return;
        }
        self.token_counter += 1;
        let session_token = self
            .minter
            .derive_u32(u64::from(u32::MAX), self.token_counter)
            .max(1);
        let password = self.password_challenge(from, nonce, minted_ms);
        let prologue = crypto::prologue(
            self.protocol_id,
            nonce,
            init.version,
            &init.cookie,
            password.as_ref(),
        );
        self.key_exchanges_this_receive += 1;
        let _span = tracing::trace_span!("regia_net::server_key_exchange").entered();
        match accept_handshake(&identity, &prologue, &init.noise, session_token) {
            Ok((mut link, noise)) => {
                link.set_rekey_policy(self.config.rekey);
                let reply = KeyReply {
                    client_nonce: nonce,
                    noise,
                }
                .to_datagram();
                self.totals.handshakes += 1;
                let entry = PendingHandshake {
                    client_nonce: nonce,
                    first_message: init.noise,
                    reply: reply.clone(),
                    link,
                    minted_ms,
                    created_ms: self.now_ms,
                };
                if shared {
                    self.pending.insert_shared(from, entry);
                } else {
                    self.pending.insert(from, entry);
                }
                self.emit(reply, from);
            }
            Err(e) => {
                self.totals.auth_failed += 1;
                tracing::debug!(target: "regia_net", %from, error = %e, "key exchange refused");
            }
        }
    }

    /// A sealed record: from a connected peer, the join of a pending handshake (also from another
    /// port of the handshake's IP, when the NAT moved the client after the `KeyReply`), or a
    /// connected peer whose address changed (NAT rebinding, ADR-2416). Nothing here acts on a byte
    /// before the tag verified.
    fn on_sealed(&mut self, body: &[u8], from: SocketAddr) {
        let Some(header) = SealedHeader::parse(body) else {
            self.totals.malformed += 1;
            return;
        };
        let peer = self
            .session
            .peer_by_addr_counted(from)
            .filter(|p| self.conns.get(p).is_some_and(|pc| pc.token == header.token));
        if let Some(peer) = peer {
            // The rate check runs before the open (spec 120 § 11.3): a flood costs no cipher work.
            if self.over_rate(peer, body.len()) {
                return;
            }
            let (kind, plain) = match self.open_peer_record(peer, header) {
                Opened::Record(kind, plain) => (kind, plain),
                // The peer's own record, scored by `open_peer_record`: it keeps what the rate
                // check took.
                Opened::UnknownKind => return,
                Opened::Failed => {
                    // Not this peer's (a forged or replayed record from its address): give back
                    // what the rate check took, so it never counts toward the peer's rate, slice
                    // or flood timer (ADR-8606).
                    self.refund_unopened(peer, body.len());
                    return;
                }
            };
            if let Some(pc) = self.conns.get_mut(&peer) {
                pc.path.heard_primary(self.now_ms);
            }
            self.on_peer_record(peer, kind, &plain, from);
            return;
        }
        if !self.take_unattributed(from) {
            return;
        }
        if self.resumes.has_token(header.token) {
            self.on_resume_confirm(header, from);
            return;
        }
        let Some(at) = self.pending_join_row(header.token, from) else {
            self.on_rebind(header, from);
            return;
        };
        let Some(entry) = self.pending.get_mut(at) else {
            return;
        };
        let (nonce, minted_ms, hash) = (entry.client_nonce, entry.minted_ms, *entry.link.handshake_hash());
        // A record that fails here changes nothing: the window and the keys move only after the
        // tag verified, and the row stays where it is.
        let Some((kind, plain)) = self.totals.note_open(entry.link.open(header)) else {
            return;
        };
        if kind != SealedKind::Join {
            self.totals.malformed += 1;
            return;
        }
        if at != from {
            // The join authenticated under this handshake's keys: the client's NAT gave it a new
            // port after the `KeyReply`. The row follows, so the accept or deny goes to `from`.
            if !self.pending.move_entry(at, from) {
                return;
            }
            tracing::info!(target: "regia_net", old = %at, new = %from, "handshake moved to a new port");
        }
        let Ok((token, capable)) = JoinToken::decode_join(&plain) else {
            self.totals.malformed += 1;
            return;
        };
        let pw_nonce =
            crypto::bind_password_nonce(&self.minter.password_nonce(from, nonce, minted_ms), &hash);
        self.admit(from, nonce, token, pw_nonce, capable, JoinPath::Sealed);
    }

    /// The pending handshake a sealed record with session `token` from `from` may be the join of:
    /// the row at `from` itself, or, when `from` holds no row, the row of another port of the same
    /// IP (found by token through the table's index, no scan), whose client the NAT moved after the
    /// `KeyReply`. Nothing is moved here: the caller opens the record under that
    /// row's keys first.
    fn pending_join_row(&self, token: u32, from: SocketAddr) -> Option<SocketAddr> {
        match self.pending.get(from) {
            Some(entry) => (entry.link.token() == token).then_some(from),
            None => self.pending.moved_from(from, token),
        }
    }

    /// One authenticated record of a connected peer. Every one proves the peer alive, a `Join`
    /// resend for a lost accept included (spec 120 § 10.3, adversarial row 9). `source` says
    /// whether its refusals may score the peer (ADR-8606).
    fn on_peer_record(&mut self, peer: PeerId, kind: SealedKind, plain: &[u8], from: SocketAddr) {
        self.session.touch(peer, self.now_ms);
        // A record that never reaches `Connection::receive` is still the peer's traffic: it runs
        // the stall clock of a waiting reassembly, or a drip of them would hold a gap past the
        // ceiling (spec 120 § 5.2, ADR-8883). Only an authenticated one counts (ADR-8717).
        // Every record here is the peer's own: plain links only bring payloads this way.
        if matches!(kind, SealedKind::Join | SealedKind::Accept | SealedKind::Deny)
            && !self.note_record_traffic(peer)
        {
            return;
        }
        match kind {
            SealedKind::Payload => self.deliver(peer, plain),
            // Clients only ever leave; whatever reason byte they send is reported as `Left`.
            SealedKind::Disconnect => {
                self.drop_peer(peer, DisconnectReason::Left, false);
            }
            // Our accept was lost; answer again. An honest client resends exactly its encoded
            // `JoinToken`: any other body is the peer's own malformation and scores (ADR-8734,
            // the ADR-8606 rule: authenticated, then failed decode).
            SealedKind::Join => {
                if JoinToken::decode_join(plain).is_err() {
                    self.totals.malformed += 1;
                    tracing::debug!(target: "regia_net", %peer, "connected peer's Join does not decode");
                    self.charge_malformed(peer, MALFORMED_WEIGHT);
                    return;
                }
                let Some(pc) = self.conns.get_mut(&peer) else {
                    return;
                };
                if std::mem::replace(&mut pc.accept_resent, true) {
                    return;
                }
                self.send_accept(peer, from);
            }
            // Only the server sends these. An authenticated one is a broken or hostile client,
            // never a lossy link (a damaged record fails its tag): it scores (ADR-8606 residual
            // (c), closed by ADR-8666).
            SealedKind::Accept | SealedKind::Deny => {
                self.totals.malformed += 1;
                tracing::debug!(target: "regia_net", %peer, ?kind, "server-only sealed kind from a client");
                self.charge_malformed(peer, MALFORMED_WEIGHT);
            }
        }
    }

    /// Counts one authenticated non-payload record of `peer` toward a stalled reassembly
    /// (`Connection::note_authenticated_record`). False when the stall passed its deadline: the
    /// peer has failed its link and is gone, the way `deliver` drops one.
    fn note_record_traffic(&mut self, peer: PeerId) -> bool {
        let now = self.now_ms;
        let Some(pc) = self.conns.get_mut(&peer) else {
            return true;
        };
        let Err(error) = pc.conn.note_authenticated_record(now) else {
            return true;
        };
        let kind = pc
            .conn
            .failure()
            .map_or(RejectKind::ReassemblyStalled, RejectKind::from);
        self.totals.malformed += 1;
        tracing::info!(target: "regia_net", %peer, kind = kind.as_str(), %error, "peer failed its link");
        self.raise_rejected(peer, kind, error);
        self.drop_peer(peer, DisconnectReason::ProtocolError, true);
        false
    }

    /// Opens a sealed record under `peer`'s session keys and counts the result (ADR-8606,
    /// ADR-8666). A record whose tag verified but whose kind byte names no [`SealedKind`] is the
    /// peer's own malformation: it is counted in `totals.malformed` and scores
    /// [`MALFORMED_WEIGHT`] here ([`Opened::UnknownKind`]). A record that failed its open is
    /// counted by its error and charged to no one.
    fn open_peer_record(&mut self, peer: PeerId, header: SealedHeader<'_>) -> Opened {
        self.peer_opens += 1;
        let Some(link) = self.conns.get_mut(&peer).and_then(|pc| pc.link.as_mut()) else {
            self.totals.auth_failed += 1;
            return Opened::Failed;
        };
        let (byte, plain) = match link.open_kind_byte(header) {
            Ok(record) => record,
            Err(e) => {
                let _ = self.totals.note_open(Err(e));
                return Opened::Failed;
            }
        };
        self.totals.opened_in += 1;
        match SealedKind::from_u8(byte) {
            Some(kind) => Opened::Record(kind, plain),
            None => {
                self.unknown_sealed_kind(peer, byte);
                Opened::UnknownKind
            }
        }
    }

    /// Counts and scores a record that authenticated under `peer`'s keys but whose kind byte
    /// names no [`SealedKind`] (ADR-8666): the tag proves it is the peer's, and no lossy or
    /// reordering link makes one.
    fn unknown_sealed_kind(&mut self, peer: PeerId, byte: u8) {
        self.totals.malformed += 1;
        tracing::debug!(target: "regia_net", %peer, kind = byte, "authenticated record of an unknown kind");
        self.charge_malformed(peer, MALFORMED_WEIGHT);
    }

    /// A sealed record from an address no peer holds, carrying a sealed peer's token: the client's
    /// NAT may have given it a new address mid-session, or someone copied the record and raced it
    /// from elsewhere (soak finding F1). The address proves nothing (RFC 9000 § 9.3), so the record
    /// only makes the address a *candidate* (ADR-8299): it must come within that address's
    /// trial-open budget, be newer than any record the peer sent, come from no banned address and
    /// authenticate under the peer's key. Its payload is then delivered (it is authentic), the peer
    /// stays on its validated address, and a probe goes to the candidate alone; the peer moves when
    /// a record from the candidate acknowledges the probe ([`crate::path`]).
    fn on_rebind(&mut self, header: SealedHeader<'_>, from: SocketAddr) {
        let Some(peer) = self
            .tokens
            .get(&header.token)
            .copied()
            // The token must still be the peer's own: a stale map row never selects it.
            .filter(|p| {
                self.conns
                    .get(p)
                    .is_some_and(|pc| pc.link.is_some() && pc.token == header.token)
            })
        else {
            self.totals.auth_failed += 1;
            return;
        };
        let len = crate::crypto::SEALED_HEADER_BYTES + header.ciphertext.len();
        if !self.candidate_allowed(peer, header.token, from) {
            self.refuse_rebind(peer);
            return;
        }
        let counter = header.record_counter();
        let stale = self.stale_sealed(peer, counter);
        let recent = self
            .conns
            .get(&peer)
            .and_then(|pc| pc.link.as_ref())
            .and_then(|l| l.newest_counter())
            .is_some_and(|n| n.saturating_sub(counter) < crate::path::DUPLICATE_CANDIDATE_RECORDS);
        let Some(link) = self.conns.get_mut(&peer).and_then(|pc| pc.link.as_mut()) else {
            return;
        };
        if stale {
            // Not newer than the peer's newest: it cannot start a move by itself (§ 9.3). A record
            // never seen (reordered across a move) is authentic content: deliver it on the
            // validated path.
            match link.open_kind_byte(header) {
                Ok((byte, plain)) => {
                    self.totals.opened_in += 1;
                    match SealedKind::from_u8(byte) {
                        Some(kind) => {
                            if self.over_rate(peer, len) {
                                return;
                            }
                            if let Some(primary) = self.session.peer(peer).map(|p| p.addr) {
                                self.on_peer_record(peer, kind, &plain, primary);
                            }
                        }
                        // Scored as the peer's, and a refused rebind like the fresh branch's
                        // (ADR-8734): the address does not become a candidate on it.
                        None => {
                            self.unknown_sealed_kind(peer, byte);
                            self.refuse_rebind(peer);
                        }
                    }
                    return;
                }
                Err(crate::crypto::CryptoError::Replay) => {}
                Err(e) => {
                    let _ = self.totals.note_open(Err(e));
                    self.refuse_rebind(peer);
                    return;
                }
            }
            let Some(link) = self.conns.get_mut(&peer).and_then(|pc| pc.link.as_mut()) else {
                return;
            };
            // Already seen: a copy raced from elsewhere may have delivered it first while the
            // peer's NAT really moved it here. The genuine duplicate still shows the peer at this
            // address and still answers a probe sent here; its content was delivered already.
            let opened = if recent {
                link.open_duplicate(header)
            } else {
                Err(crate::crypto::CryptoError::Replay)
            };
            match opened {
                Ok((SealedKind::Payload, plain)) => self.on_candidate_duplicate(peer, &plain, from, len),
                Ok(_) => self.refuse_rebind(peer),
                Err(_) => {
                    self.totals.replayed += 1;
                    self.refuse_rebind(peer);
                }
            }
            return;
        }
        match self.open_peer_record(peer, header) {
            Opened::Record(kind, plain) => {
                // The peer's own record, whichever address it came from, so it counts against the
                // peer's rate and flood timer. Charged after the open: a forged record must not
                // spend an honest peer's rate.
                if !self.over_rate(peer, len) {
                    self.on_candidate_record(peer, kind, &plain, from, len);
                }
            }
            // Scored as the peer's; the address does not become a candidate on it.
            Opened::UnknownKind | Opened::Failed => self.refuse_rebind(peer),
        }
    }

    /// A plain-link packet from an address no peer holds, carrying a plain peer's token: the same
    /// candidate and probe as [`Self::on_rebind`] (ADR-8299). A plain link has no key, so the
    /// token and a packet sequence newer than any received stand in for the tag; the probe still
    /// has to be answered from the new address before the peer moves.
    fn on_plain_rebind(&mut self, body: &[u8], from: SocketAddr) -> bool {
        let Some(token) = body
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
        else {
            return false;
        };
        let Some(peer) = self.tokens.get(&token).copied().filter(|p| {
            self.conns
                .get(p)
                .is_some_and(|pc| pc.link.is_none() && pc.token == token)
        }) else {
            return false;
        };
        let packet = &body[4..];
        let newer = self
            .conns
            .get(&peer)
            .is_some_and(|pc| pc.conn.is_newer_packet(packet));
        if !self.candidate_allowed(peer, token, from) || !newer {
            self.refuse_rebind(peer);
            return true;
        }
        self.on_plain_candidate_packet(peer, packet, from, CONNECTED_HEADER_BYTES + packet.len());
        true
    }

    /// A plain-link packet from candidate address `from` (`len` datagram bytes) that passed the
    /// cheap checks (KI-NT-018, ADR-10077). A plain link has no tag: until a packet from `from`
    /// answers the probe, nothing proves the packet is the peer's, so it is held, not applied
    /// (the sealed path applies an authentic record at once). When one acknowledges the probe,
    /// the peer moves and the held packets are applied in arrival order, then this one. A
    /// candidate that never validates takes its packets with it when it goes idle or is replaced.
    fn on_plain_candidate_packet(&mut self, peer: PeerId, packet: &[u8], from: SocketAddr, len: usize) {
        let now = self.now_ms;
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        if pc.path.validates(from, packet) {
            let held = pc.path.take_held(from);
            self.move_peer(peer, from);
            for p in &held {
                self.on_peer_record(peer, SealedKind::Payload, p, from);
            }
            self.on_peer_record(peer, SealedKind::Payload, packet, from);
            return;
        }
        pc.path.note(from, len, now);
        if !pc.path.hold(from, packet) {
            // Over the hold's bound: dropped unapplied, counted like a refused record.
            self.refuse_rebind(peer);
        }
        self.probe_path(peer, from);
    }

    /// Counts a refused record from a new address, process-wide and on the peer's row.
    fn refuse_rebind(&mut self, peer: PeerId) {
        self.totals.rebinds_refused += 1;
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.rebinds_refused += 1;
        }
    }

    /// The cheap checks of a candidate address, before any cipher work and cheapest first: the
    /// address's trial-open budget for this peer (one keyed hash, counted here), no other peer at
    /// the address (one map probe), then the ban list. The per-IP cap is not applied: a peer that
    /// moves keeps its one slot, whatever block it moves into (ADR-8299, carrier-grade NAT). An
    /// address that already authenticated a record of this peer (a live candidate) is past the
    /// trial budget: its records are opened like the validated address's, so the genuine records
    /// that carry the probe's answer are never refused for budget (ADR-8422).
    fn candidate_allowed(&mut self, peer: PeerId, token: u32, from: SocketAddr) -> bool {
        let now = self.now_ms;
        let known = self
            .conns
            .get(&peer)
            .is_some_and(|pc| pc.path.is_candidate(from, now));
        if !known && !self.path_limiter.admit(token, from, now) {
            return false;
        }
        if self.session.peer_by_addr(from).is_some_and(|p| p != peer) {
            return false;
        }
        !self.is_ip_banned(from.ip())
    }

    /// True when a sealed record's counter is not newer than every record the peer sent (§ 9.3:
    /// only the newest record may start a move).
    fn stale_sealed(&self, peer: PeerId, counter: u64) -> bool {
        self.conns
            .get(&peer)
            .and_then(|pc| pc.link.as_ref())
            .and_then(|l| l.newest_counter())
            .is_some_and(|n| counter <= n)
    }

    /// One authentic record from candidate address `from` (`len` datagram bytes). If it
    /// acknowledges the probe sent there, the path is validated and the peer moves; otherwise its
    /// content is handled on the validated path and the candidate is probed, within the
    /// anti-amplification limit. A plain link's packet never comes here: nothing authenticated
    /// it, so it is held until its address validates (`on_plain_candidate_packet`, ADR-10077).
    fn on_candidate_record(
        &mut self,
        peer: PeerId,
        kind: SealedKind,
        plain: &[u8],
        from: SocketAddr,
        len: usize,
    ) {
        let now = self.now_ms;
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        let validated = kind == SealedKind::Payload && pc.path.validates(from, plain);
        if validated {
            // It answered the probe sent to `from`: the address is the peer's now.
            self.move_peer(peer, from);
            self.on_peer_record(peer, kind, plain, from);
            return;
        }
        pc.path.note(from, len, now);
        let Some(primary) = self.session.peer(peer).map(|p| p.addr) else {
            return;
        };
        // Authentic, so it counts as the peer's (a copy of a genuine record carries the genuine
        // content); any answer goes to the validated address.
        self.on_peer_record(peer, kind, plain, primary);
        self.probe_path(peer, from);
    }

    /// The genuine copy of a record already delivered, from candidate address `from`: validates
    /// the candidate when it acknowledges the probe sent there; otherwise it counts as refused
    /// (nothing in it is let in), and the address is noted and probed. Nothing is delivered again.
    fn on_candidate_duplicate(&mut self, peer: PeerId, plain: &[u8], from: SocketAddr, len: usize) {
        let now = self.now_ms;
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        if pc.path.validates(from, plain) {
            self.move_peer(peer, from);
            return;
        }
        pc.path.note(from, len, now);
        self.refuse_rebind(peer);
        self.probe_path(peer, from);
    }

    /// Moves `peer` to the validated address `to`. A port-only change (a NAT rebinding) keeps the
    /// round-trip estimate (RFC 9000 § 9.4; ADR-8422); a new IP address starts it again.
    fn move_peer(&mut self, peer: PeerId, to: SocketAddr) {
        let now = self.now_ms;
        let old = self.session.peer(peer).map(|p| p.addr);
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        pc.path.moved(now);
        if old.is_none_or(|o| o.ip() != to.ip()) {
            pc.conn.path_changed();
        }
        pc.rebinds += 1;
        self.session.set_peer_addr(peer, to);
        self.totals.rebinds += 1;
        tracing::info!(target: "regia_net", %peer, ?old, new = %to, "peer moved to a validated address");
    }

    /// Sends one probe to candidate `to` when its outstanding probe is due and the bytes stay
    /// within three times what it sent (RFC 9000 § 8.1).
    fn probe_path(&mut self, peer: PeerId, to: SocketAddr) {
        let now = self.now_ms;
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        let len = pc.header_bytes() + crate::connection::PACKET_HEADER_BYTES;
        if !pc.path.get(to).is_some_and(|c| c.may_probe(len, now)) {
            return;
        }
        let bytes = match pc.link.as_mut() {
            Some(link) => {
                let reserved = [0u8; SEALED_RESERVED_HEADER_BYTES];
                let (seq, packet) = pc.conn.path_probe(now, &reserved);
                match link.seal(SealedKind::Payload, &packet[SEALED_RESERVED_HEADER_BYTES..]) {
                    Ok(sealed) => {
                        self.totals.sealed_out += 1;
                        Some((seq, sealed))
                    }
                    Err(_) => None,
                }
            }
            None => {
                let header = connected_header(PacketKind::Payload, pc.token);
                Some(pc.conn.path_probe(now, &header))
            }
        };
        let Some((seq, bytes)) = bytes else {
            return;
        };
        pc.path.probed(to, seq, bytes.len(), now);
        self.totals.path_probes += 1;
        self.emit(bytes, to);
    }

    /// True for a peer on a sealed link that authenticated traffic recently.
    fn is_live_sealed_peer(&self, peer: PeerId) -> bool {
        self.peer_sealed(peer)
            && self
                .session
                .peer(peer)
                .is_some_and(|p| self.now_ms.saturating_sub(p.last_seen_ms) < SEALED_PEER_QUIET_MS)
    }

    /// True when `ip`'s address block is waiting out its wrong-password backoff (ADR-14597). Open
    /// servers and relay addresses never wait.
    fn password_waiting(&mut self, ip: IpAddr) -> bool {
        if self.gate.is_open() || self.is_shared_source(ip) {
            return false;
        }
        self.password_failures
            .retry_after_ms(&self.config.password_backoff, ip, self.now_ms)
            .is_some()
    }

    /// Counts one verified wrong password from `from` and reports it (ADR-14597).
    fn note_password_failure(&mut self, from: SocketAddr) {
        let failure = if self.is_shared_source(from.ip()) {
            crate::password_backoff::PasswordFailure {
                attempts: 0,
                retry_after_ms: 0,
            }
        } else {
            self.password_failures
                .note_failure(&self.config.password_backoff, from.ip(), self.now_ms)
        };
        tracing::info!(
            target: "regia_net",
            %from,
            attempts = failure.attempts,
            retry_after_ms = failure.retry_after_ms,
            "wrong password"
        );
        self.events.push_back(ServerEvent::PasswordRefused {
            addr: from,
            block: AddrBlock::of(from.ip()),
            attempts: failure.attempts,
            retry_after_ms: failure.retry_after_ms,
        });
    }

    /// The wrong-password backoff as `net.status` reports it (ADR-14597).
    pub fn password_backoff_status(&self) -> PasswordBackoffStatus {
        PasswordBackoffStatus {
            policy: self.config.password_backoff,
            sources: self.password_failures.len(),
            waiting: self.password_failures.waiting(self.now_ms),
            failures_total: self.password_failures.failures_total(),
            refused_total: self.password_failures.refused_total(),
        }
    }

    /// Refuses a join on the path it arrived by: sealed once there are keys. A pending resume's
    /// client already holds its accept, so its refusal is a sealed `Disconnect` on that link
    /// (ADR-8858 A1), repeated like any goodbye.
    fn deny_join(
        &mut self,
        from: SocketAddr,
        nonce: u64,
        reason: DenyReason,
        detail: &str,
        path: &mut JoinPath,
    ) {
        let pending = match path {
            JoinPath::Plain => {
                self.deny(from, nonce, reason, detail);
                return;
            }
            JoinPath::Sealed => None,
            JoinPath::Resume(pending) => Some(pending),
        };
        self.totals.denied += 1;
        tracing::info!(target: "regia_net", %from, reason = reason.as_str(), detail, "join denied");
        if let Some(pending) = pending {
            let goodbye = match reason {
                DenyReason::Full => DisconnectReason::ServerFull,
                DenyReason::Banned => DisconnectReason::Banned,
                DenyReason::ShuttingDown => DisconnectReason::ServerShutdown,
                _ => DisconnectReason::ProtocolError,
            };
            for _ in 0..DISCONNECT_REPEATS {
                // A fresh counter each time, or the copies would be replays.
                if let Ok(bytes) = pending.link.seal(SealedKind::Disconnect, &[goodbye.to_u8()]) {
                    self.totals.sealed_out += 1;
                    self.emit(bytes, from);
                }
            }
            return;
        }
        let deny = Deny {
            client_nonce: nonce,
            reason,
            detail: detail.to_owned(),
        };
        let bytes = self
            .pending
            .get_mut(from)
            .and_then(|e| e.link.seal(SealedKind::Deny, &deny.to_body()).ok());
        if let Some(bytes) = bytes {
            self.totals.sealed_out += 1;
            self.emit(bytes, from);
        }
    }

    fn on_challenge_response(&mut self, body: &[u8], from: SocketAddr) {
        let Ok((resp, capable)) = ChallengeResponse::decode_with_presentation(body) else {
            self.totals.malformed += 1;
            return;
        };
        let Some(minted_ms) = self
            .minter
            .verify(from, resp.client_nonce, &resp.cookie, self.now_ms)
        else {
            self.totals.malformed += 1;
            self.refresh_challenge(from, resp.client_nonce, PLAIN_VERSION, body.len() + 5);
            return;
        };
        let proved = self
            .answer_governor
            .take_proved(from, resp.client_nonce, self.now_ms);
        if self.config.crypto.requires(from) {
            let detail = "this link must be encrypted";
            self.deny_after_proof(
                proved,
                from,
                resp.client_nonce,
                DenyReason::EncryptionRequired,
                detail,
            );
            return;
        }
        if let Some(proved) = proved {
            self.answer_governor.refund_proved(from.ip(), proved, self.now_ms);
        }
        let pw_nonce = self.minter.password_nonce(from, resp.client_nonce, minted_ms);
        self.admit(
            from,
            resp.client_nonce,
            resp.token,
            pw_nonce,
            capable,
            JoinPath::Plain,
        );
    }

    /// The join checks, shared by the plain path, the sealed path and the key confirmation of a
    /// one-round-trip resume. `pw_nonce` is the nonce the proof answers; [`JoinPath::Sealed`]
    /// takes the session keys from the pending handshake of `from`, [`JoinPath::Resume`] brings
    /// its own link and the accept its client already holds.
    fn admit(
        &mut self,
        from: SocketAddr,
        nonce: u64,
        join_token: JoinToken,
        pw_nonce: [u8; 16],
        presentation_capable: bool,
        mut path: JoinPath,
    ) {
        let sealed = &mut path;
        let resuming = matches!(sealed, JoinPath::Resume(_));
        // After the cookie, so a forged source cannot use up a real client's joins. A resume's
        // flight was charged when it was answered (ADR-8858 A4).
        if !resuming && !self.is_shared_source(from.ip()) && !self.joins.admit(from.ip(), self.now_ms) {
            return;
        }
        let existing = self.session.peer_by_addr(from);
        if let Some(existing) = existing
            && self
                .conns
                .get(&existing)
                .is_some_and(|pc| pc.client_nonce == nonce)
        {
            // Our accept was lost; answer again. The proof of address (cookie) or the session
            // key (sealed) shows the client is alive: keep it from timing out meanwhile.
            self.session.touch(existing, self.now_ms);
            self.send_accept(existing, from);
            return;
        }
        if self.admitted.admitted_elsewhere(from, nonce, self.now_ms) {
            // This answer already made a peer from another port of its IP, and its cookie and
            // password proof bind the IP only: a copy, not a new client. No peer and no answer.
            self.totals.handshakes_refused += 1;
            return;
        }
        if self.admitted.admitted_here(from, nonce, self.now_ms) {
            // The same answer from the same address, after the peer it made left that address
            // or that nonce: a stale copy of an attempt the client already moved on from. On
            // wifi-to-cell its ticket may be spent by then, and admitting it would make a ghost
            // second peer for the same player (ADR-8623). No peer and no answer.
            self.totals.handshakes_refused += 1;
            return;
        }
        if self.closed {
            self.deny_join(from, nonce, DenyReason::ShuttingDown, "server is closing", sealed);
            return;
        }
        if self.is_ip_banned(from.ip()) {
            self.deny_join(from, nonce, DenyReason::Banned, "banned", sealed);
            return;
        }
        // An authenticated resume of a live/dormant peer retains admission. Recheck held-slot
        // returns against a gate that may have changed since their flight was answered. The ticket
        // of a peer adopted from a lost host admits it too (ADR-17781), on a sealed link only: a
        // ticket on a plain one can be read on the way.
        let admitted_resume = match &*sealed {
            JoinPath::Resume(pending) => self.resume_admitted_by_password(pending.target, &pending.claims),
            JoinPath::Sealed => join_token
                .resume
                .as_ref()
                .and_then(|ticket| self.ticket_owner(ticket))
                .is_some_and(|(peer, _)| self.adopted.contains(&peer)),
            JoinPath::Plain => false,
        };
        // A waiting block's proof is not looked at, and the wait is left as it is: the client
        // resends its join, and the resend is checked once the wait ends (ADR-14597). On the
        // sealed path its `KeyInit` was admitted before the wait began.
        if !admitted_resume && self.password_waiting(from.ip()) {
            self.totals.handshakes_refused += 1;
            return;
        }
        if !admitted_resume && !self.gate.accepts(&pw_nonce, &join_token.password_proof) {
            let detail = "wrong or missing password";
            self.deny_join(from, nonce, DenyReason::BadPassword, detail, sealed);
            // One key exchange buys one guess. If the refusal is lost the client times out.
            if matches!(sealed, JoinPath::Sealed) {
                self.pending.remove(from);
            }
            self.note_password_failure(from);
            return;
        }
        if !admitted_resume && !self.gate.is_open() {
            // The block proved the password: its count starts over. Other blocks keep theirs.
            self.password_failures.forget(from.ip());
        }
        if !crate::build_check::build_admitted(
            &self.config.build,
            &self.config.compatible_builds,
            &join_token.build,
        ) {
            let detail = format!(
                "server build {}, client build {}: {}",
                self.config.build,
                join_token.build,
                RefusalReason::BuildMismatch.advice()
            );
            self.last_refusal = Some(RefusalReason::BuildMismatch);
            self.deny_join(from, nonce, DenyReason::BuildMismatch, &detail, sealed);
            return;
        }
        let join = match G::JoinData::from_bytes(&join_token.join_data) {
            Ok(join) => join,
            Err(e) => {
                let detail = format!("join data: {e}");
                self.deny_join(from, nonce, DenyReason::InvalidJoin, &detail, sealed);
                return;
            }
        };
        if let Err(reason) = G::validate_join(&join) {
            self.deny_join(from, nonce, DenyReason::InvalidJoin, &reason, sealed);
            return;
        }
        if let Err(reason) = self.check_display_name(&join_token.name) {
            self.deny_join(from, nonce, DenyReason::InvalidJoin, &reason, sealed);
            return;
        }
        // A resume ticket names the peer this join comes back as (spec 120 § 10.3). One that
        // matches nothing (spent, expired, forged) is a fresh join. A ticket is spent once the
        // client proves it holds the newer one (ADR-8535): until then a retry with it after a
        // lost accept is the same resume again.
        let resume_match = join_token.resume.as_ref().and_then(|t| self.ticket_owner(t));
        let resume_target = resume_match.map(|(peer, _)| peer);
        let resume_retry = resume_match.is_some_and(|(_, retry)| retry);
        // A ticket of a player that left on purpose names no peer, but its block's held slot
        // (ADR-8733): the join is a new peer that the per-address cap does not count again. Only
        // from the hold's own block (ADR-8883): from another one it is a fresh join, and the hold
        // stays for its player.
        self.address_holds.expire(self.now_ms);
        let held_return = if resume_target.is_none() {
            join_token
                .resume
                .as_ref()
                .and_then(|t| self.address_holds.find(t))
                .filter(|held| same_block(*held, from.ip()))
        } else {
            None
        };
        if join_token.resume.is_some() && resume_target.is_none() && held_return.is_none() {
            self.totals.resumes_refused += 1;
        }
        // A pending resume is admitted as what its flight was answered for, or not at all: the
        // same peer with the ticket's epoch still inside its window (another resume confirmed
        // since made it single use, ADR-8858 A2), or the held slot from its own block. It never
        // becomes a fresh join.
        if let JoinPath::Resume(pending) = &*sealed {
            let stands = match (pending.target, resume_target) {
                (ResumeTarget::Peer(want), Some(target)) if want == target => self
                    .resume_epochs(target)
                    .ok_or(ResumeRefusal::NoPeer)
                    .and_then(|epochs| epochs.check(pending.claims.epoch)),
                (ResumeTarget::HeldSlot(_), None)
                    if held_return.is_some_and(|h| same_block(h, from.ip())) =>
                {
                    Ok(())
                }
                _ => Err(ResumeRefusal::NoPeer),
            };
            if let Err(why) = stands {
                self.note_resume_refusal(why);
                self.deny_join(from, nonce, DenyReason::InvalidJoin, why.as_str(), sealed);
                return;
            }
        }
        // Only a join that passed every check may replace the peer at its address, so a refused
        // one costs that peer nothing. The store hook runs after the live-peer, per-address and
        // capacity checks, so a restarted client, a full address and a full server do not open a
        // store session they will not keep. A quiet peer at this address is dropped (to dormant)
        // before the hook runs, so a join the hook then refuses has still replaced it.
        if let Some(existing) = existing
            && Some(existing) != resume_target
        {
            if self.is_live_sealed_peer(existing) {
                // Reading traffic and forging its source is enough to get here. A restarted
                // client keeps resending until the old peer has gone quiet.
                self.totals.handshakes_refused += 1;
                if resuming {
                    // A resume's client believes it is connected: tell it.
                    let detail = "another live connection holds this address";
                    self.deny_join(from, nonce, DenyReason::Full, detail, sealed);
                }
                return;
            }
            // The old peer went quiet and a new handshake proved this address: a restarted
            // client, or a NAT that gave the port to the same player again. That is a lost link,
            // not a quit: `Timeout` lets the session hold the player's grace slot for the token
            // the new link will present (spec 120 § 10.3, adversarial row 8).
            self.drop_peer(existing, DisconnectReason::Timeout, false);
        }
        let name = join_token.name.clone();
        // A resume comes back in the role its peer or hold has (N-27, ADR-11576).
        let role = resume_target
            .and_then(|target| self.held_role(target))
            .unwrap_or(join_token.role);
        if self.per_address_refuses(from.ip(), resume_target, held_return) {
            let detail = "too many connections from this address";
            self.deny_join(from, nonce, DenyReason::Full, detail, sealed);
            return;
        }
        if self.ticket_check.is_some() && resume_target.is_none() {
            // The same store ticket as a dormant hold: that player is back without its resume
            // token (a restarted process). Its hold, and the store session it kept, end first, so
            // the store does not see the ticket twice and the held slot is free again.
            // An empty ticket names nobody. A hold is kept when ending it could not admit this
            // join: the join's role is full and the hold is not in that role.
            let ticket = G::join_ticket(&join);
            let role_full = self.session.is_full_for(role);
            let returning: Vec<PeerId> = self
                .dormant
                .iter()
                .filter(|(_, d)| !ticket.is_empty() && d.store_ticket.as_deref() == Some(ticket))
                .filter(|(_, d)| !role_full || d.role == role)
                .map(|(peer, _)| *peer)
                .collect();
            for peer in returning {
                self.end_dormancy(peer, DisconnectReason::Timeout);
            }
        }
        if resume_target.is_none() && self.session.is_full_for(role) {
            // Spectators have slots of their own (wire 7 N-27, ADR-11576); the code stays `full`.
            let detail = match role {
                PeerRole::Spectator => {
                    self.spectators.refused_full += 1;
                    crate::spectator::SPECTATOR_FULL_DETAIL
                }
                PeerRole::Player => "server is full",
            };
            self.deny_join(from, nonce, DenyReason::Full, detail, sealed);
            return;
        }
        // A resume that presents the store ticket its peer already holds keeps that session: the
        // store vouched for these bytes, and checking them again would be a duplicate.
        let carried = resume_target.and_then(|target| match self.conns.get(&target) {
            Some(pc) => pc.store_ticket.clone(),
            None => self.dormant.get(&target).and_then(|d| d.store_ticket.clone()),
        });
        let accepted_ticket = if let Some(hook) = &self.ticket_check {
            let ticket = G::join_ticket(&join);
            if carried.as_deref() == Some(ticket) {
                carried
            } else {
                match hook.verdict(ticket) {
                    TicketVerdict::Refuse => {
                        self.deny_join(from, nonce, DenyReason::InvalidJoin, TicketRefused::CODE, sealed);
                        return;
                    }
                    TicketVerdict::Admit | TicketVerdict::Pending => Some(ticket.to_vec()),
                }
            }
        } else {
            None
        };
        let mut retry_tickets = UnconfirmedTokens::default();
        // A resumed peer keeps its resume epochs (ADR-8858 A2); a new peer starts at none.
        let mut epochs = ResumeEpochs::default();
        // The grade the resumed peer showed last, on its old connection or its hold (ADR-8889).
        let mut shown_before = None;
        let peer = match resume_target {
            Some(target) => {
                // The resumed peer's earlier store session (live or dormant) is replaced by the
                // one this join's ticket just opened.
                let mut old_store_ticket = None;
                // The tickets the client may still hold: the ones the old connection or hold kept
                // unconfirmed, and its newest, which the accept this join gets replaces (ADR-8623).
                let mut held = None;
                if let Some(old) = self.conns.remove(&target) {
                    // Live-token takeover: the old connection goes without a goodbye or an
                    // event; the peer's game state carries on under the new one. Its session
                    // token goes with it, the way `drop_peer` removes it: a packet that still
                    // carries it must not select this peer.
                    if self.tokens.get(&old.token) == Some(&target) {
                        self.tokens.remove(&old.token);
                    }
                    self.reassembly.release(old.conn.reliable_buffered_bytes());
                    shown_before = Some(old.quality.quality().grade);
                    old_store_ticket = old.store_ticket;
                    epochs = old.epochs;
                    held = Some((old.ticket, old.retry_tickets));
                    self.session.remove_peer(target);
                    self.driver.remove_peer(target);
                    self.early_inputs.remove(&target);
                    self.governor.remove(&target);
                    self.totals.resume_takeovers += 1;
                }
                if let Some(d) = self.dormant.remove(&target) {
                    if held.is_none() {
                        epochs = d.epochs;
                    }
                    shown_before = shown_before.or(Some(d.grade));
                    old_store_ticket = old_store_ticket.or(d.store_ticket);
                    held = held.or(Some((d.ticket, d.retry_tickets)));
                }
                if let (Some((newest, chain)), Some(presented)) = (held, join_token.resume) {
                    retry_tickets =
                        chain.after_resume(newest, presented, self.now_ms, self.config.resume_grace_ms);
                }
                self.end_replaced_store_ticket(old_store_ticket, accepted_ticket.as_deref());
                if !self
                    .session
                    .add_peer_as(target, from, name.clone(), role, self.now_ms)
                {
                    self.end_store_ticket(accepted_ticket.as_deref());
                    self.deny_join(from, nonce, DenyReason::Full, "server is full", sealed);
                    return;
                }
                self.totals.resumes += 1;
                if resume_retry {
                    self.totals.resume_retries += 1;
                }
                target
            }
            None => {
                let added = match &*sealed {
                    // The held slot's return joins under the id its accept already named.
                    JoinPath::Resume(pending) => {
                        let id = pending.target.peer();
                        self.session
                            .add_peer_as(id, from, name.clone(), role, self.now_ms)
                            .then_some(id)
                    }
                    JoinPath::Plain | JoinPath::Sealed => {
                        self.session.add_peer(from, name.clone(), role, self.now_ms)
                    }
                };
                let Some(peer) = added else {
                    self.end_store_ticket(accepted_ticket.as_deref());
                    self.deny_join(from, nonce, DenyReason::Full, "server is full", sealed);
                    return;
                };
                // A held-slot return claims the hold and keeps the ticket it presented on the
                // new peer's unconfirmed chain (ADR-8883): until the client confirms, a retry
                // with that ticket after a lost accept is this peer again (a takeover, or a resume
                // once it went dormant), and the hold is spent only at the confirmation.
                if held_return.is_some()
                    && let Some(ticket) = join_token.resume
                    && self.address_holds.claim(&ticket)
                {
                    self.hold_claims.insert(peer, ticket);
                    retry_tickets =
                        retry_tickets.after_resume(ticket, ticket, self.now_ms, self.config.resume_grace_ms);
                }
                peer
            }
        };
        self.admitted.insert(from, nonce, self.now_ms);
        // A resume's link, tickets and epoch were made when its flight was answered.
        let (link, accepted) = match path {
            JoinPath::Plain => (None, None),
            JoinPath::Sealed => (self.pending.remove(from).map(|e| Box::new(e.link)), None),
            JoinPath::Resume(pending) => {
                let pending = *pending;
                if resume_target.is_none() {
                    epochs = pending.epochs;
                }
                (
                    Some(Box::new(pending.link)),
                    Some((pending.ticket, pending.resumption, pending.accept_epoch)),
                )
            }
        };
        let token = match &link {
            Some(link) => link.token(),
            None => {
                self.token_counter += 1;
                self.minter
                    .derive_u32(u64::from(peer.0), self.token_counter)
                    .max(1)
            }
        };
        let mut conn = Connection::new(self.config.link.clone());
        conn.set_tick_rate(self.config.tick_rate_hz);
        conn.set_spread_unreliable(self.spread_unreliable);
        let header_bytes = if link.is_some() {
            SEALED_RESERVED_HEADER_BYTES
        } else {
            CONNECTED_HEADER_BYTES
        };
        conn.limit_packet_bytes(self.socket.max_datagram_size(from), header_bytes);
        let (ticket, resumption, accept_epoch) = match accepted {
            Some(accepted) => accepted,
            None => {
                let ticket = self.mint_ticket(peer);
                let psk = link.as_ref().map(|link| *link.resume_psk());
                let (resumption, accept_epoch) =
                    self.mint_resumption(peer, from, ticket, psk, &mut epochs, &join_token.build);
                (ticket, resumption, accept_epoch)
            }
        };
        self.conns.insert(
            peer,
            PeerConn {
                presentation_capable,
                presentation_offer: None,
                conn,
                token,
                client_nonce: nonce,
                last_sync_ms: None,
                last_sync_tick: None,
                slow_syncs: 0,
                pending_sync: None,
                inputs_too_far_ahead: 0,
                arrivals: InputArrivals::default(),
                pending_feedback: None,
                last_feedback: None,
                quality: QualityTracker::default(),
                link,
                unreliable: 0,
                reliable: 0,
                accept_resent: false,
                inbound: PeerInbound::new(&self.inbound_rates, self.now_ms),
                path: PathState::default(),
                delay: (role == PeerRole::Spectator && self.config.spectator_delay_ticks > 0)
                    .then(Box::default),
                rebinds: 0,
                rebinds_refused: 0,
                ticket,
                resumption,
                epochs,
                accept_epoch,
                store_ticket: accepted_ticket,
                // Every older ticket stays good for a retry until the client confirms.
                retry_tickets,
                accepts_compressed: false,
                compression: PayloadCompressionStats::default(),
            },
        );
        self.tokens.insert(token, peer);
        self.early_inputs.remove(&peer);
        if role == PeerRole::Player {
            if let Some(gate) = &self.presentation {
                gate.lock()
                    .level
                    .join(crate::NetPlayerId { peer, local: 0 }, presentation_capable);
            }
            self.driver.add_peer(peer);
        }
        self.totals.accepted += 1;
        tracing::info!(target: "regia_net", %peer, %from, name = %name, role = role.as_str(), "peer joined");
        if !resuming {
            self.send_accept(peer, from);
        }
        if resume_target.is_some() {
            tracing::info!(target: "regia_net", %peer, "peer resumed");
            self.events.push_back(ServerEvent::PeerResumed {
                peer,
                name,
                role,
                join,
            });
            // The new connection grades afresh; a scoreboard that showed the old one's grade
            // (`Interrupted` after the timeout) hears the change (ADR-8889).
            let to = self
                .conns
                .get(&peer)
                .map_or(LinkGrade::Good, |pc| pc.quality.quality().grade);
            if let Some(from) = shown_before.filter(|from| *from != to) {
                self.events
                    .push_back(quality_event(peer, crate::quality::GradeChange { from, to }));
            }
        } else {
            self.events.push_back(ServerEvent::PeerJoined {
                peer,
                name,
                role,
                join,
            });
        }
    }

    /// The wire 7 class a join of `role` gets (N-27, ADR-11576).
    fn class_for(&self, role: PeerRole) -> crate::handshake::ConnectionClass {
        match role {
            PeerRole::Player => crate::handshake::ConnectionClass::Player,
            PeerRole::Spectator => crate::handshake::ConnectionClass::Spectator {
                delay_ticks: self.config.spectator_delay_ticks,
            },
        }
    }

    /// The server tick a peer of `role` is told: a spectator's is
    /// [`ServerConfig::spectator_delay_ticks`] behind (N-27, ADR-11576).
    fn tick_for(&self, role: PeerRole) -> u64 {
        match role {
            PeerRole::Player => self.driver.tick(),
            PeerRole::Spectator => self
                .driver
                .tick()
                .saturating_sub(u64::from(self.config.spectator_delay_ticks)),
        }
    }

    /// The tick the spectator hold stamps and releases in.
    fn hold_tick(&self) -> u64 {
        self.spectator_tick.unwrap_or_else(|| self.driver.tick())
    }

    /// The role a resume of `peer` comes back in: its live connection's or its hold's.
    fn held_role(&self, peer: PeerId) -> Option<PeerRole> {
        self.session
            .peer(peer)
            .map(|p| p.role)
            .or_else(|| self.dormant.get(&peer).map(|d| d.role))
    }

    fn send_accept(&mut self, peer: PeerId, to: SocketAddr) {
        let tick_rate_hz = self.config.tick_rate_hz.min(u32::from(u16::MAX)) as u16;
        // Wire 7 (N-27, ADR-11576): a spectator's class carries its delay, and its clock starts on
        // the delayed timeline.
        let role = self.session.peer(peer).map_or(PeerRole::Player, |p| p.role);
        let class = self.class_for(role);
        let server_tick = self.tick_for(role);
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        let accept = Accept {
            client_nonce: pc.client_nonce,
            session_token: pc.token,
            peer_id: u16::try_from(peer.0).unwrap_or(u16::MAX),
            tick_rate_hz,
            server_tick,
            resume_ticket: pc.ticket,
            resumption: pc.resumption,
            class,
        };
        let bytes = match pc.link.as_mut() {
            Some(link) => link.seal(SealedKind::Accept, &accept.to_body()).ok(),
            None => Some(accept.to_datagram()),
        };
        if let Some(bytes) = bytes {
            self.totals.sealed_out += u64::from(pc.link.is_some());
            self.emit(bytes, to);
        }
    }

    fn connected_peer(&mut self, body: &[u8], from: SocketAddr) -> Option<(PeerId, usize)> {
        let token = u32::from_le_bytes(body.get(..4)?.try_into().ok()?);
        let peer = self.session.peer_by_addr_counted(from)?;
        (self.conns.get(&peer)?.token == token).then_some((peer, 4))
    }

    fn on_payload(&mut self, body: &[u8], from: SocketAddr) {
        let Some((peer, skip)) = self.connected_peer(body, from) else {
            if !self.take_unattributed(from) {
                return;
            }
            if !(self.session.peer_by_addr(from).is_none() && self.on_plain_rebind(body, from)) {
                self.totals.malformed += 1;
            }
            return;
        };
        if self.peer_sealed(peer) {
            // The token is visible on the wire; on a sealed link it proves nothing.
            self.totals.auth_failed += 1;
            return;
        }
        if self.over_rate(peer, body.len()) {
            return;
        }
        if let Some(pc) = self.conns.get_mut(&peer) {
            pc.path.heard_primary(self.now_ms);
        }
        self.deliver(peer, &body[skip..]);
    }

    /// Hands one authenticated packet body (on a plain link: one from the peer's validated
    /// address) to the peer's connection; its refusals score the peer (ADR-8606). A plain packet
    /// from an address the peer has not validated never comes here (ADR-10077, KI-NT-018): it is
    /// held until the address validates, and dropped if it never does.
    fn deliver(&mut self, peer: PeerId, packet: &[u8]) {
        let now = self.now_ms;
        let received = {
            let Some(pc) = self.conns.get_mut(&peer) else {
                return;
            };
            pc.conn
                .receive_within(packet, now, &mut self.reassembly)
                .map(|()| {
                    // The client holds this connection's accept: every older ticket is spent
                    // for good (ADR-8535, ADR-8623).
                    pc.retry_tickets.confirm();
                    // And every resumption ticket of an older epoch (ADR-8858 A2).
                    pc.epochs.confirm(pc.accept_epoch);
                    let mut messages = Vec::new();
                    while let Some(m) = pc.conn.next_message() {
                        messages.push(m);
                    }
                    messages
                })
        };
        if received.is_ok()
            && !self.hold_claims.is_empty()
            && let Some(ticket) = self.hold_claims.remove(&peer)
            && self.address_holds.take(&ticket)
        {
            // The held-slot return confirmed its accept: the hold is spent (ADR-8883).
            self.totals.held_slot_returns += 1;
        }
        let messages = match received {
            Ok(messages) => messages,
            Err(e) => {
                self.totals.malformed += 1;
                let failure = self.conns.get(&peer).and_then(|pc| pc.conn.failure());
                if let Some(failure) = failure {
                    // A protocol violation of the reliable stream (spec 120 § 5.2, § 11.2): named,
                    // and the sender goes at once.
                    let kind = RejectKind::from(failure);
                    tracing::info!(target: "regia_net", %peer, kind = kind.as_str(), error = %e, "peer failed its link");
                    self.raise_rejected(peer, kind, e);
                    self.drop_peer(peer, DisconnectReason::ProtocolError, true);
                } else if matches!(e, WireError::TooLong { .. }) {
                    self.drop_peer(peer, DisconnectReason::ProtocolError, true);
                } else {
                    // An authenticated packet the connection could not parse (ADR-8606): a damaged
                    // datagram fails its tag first, and a late or duplicated one is dropped before
                    // this, so only a broken or hostile sender gets here.
                    self.charge_malformed(peer, MALFORMED_WEIGHT);
                }
                return;
            }
        };
        self.session.touch(peer, now);
        // Restored only on proof that the peer hears the server too: a probe from a client that
        // no longer receives anything acknowledges nothing new (ADR-7995).
        let heard = self
            .conns
            .get(&peer)
            .is_some_and(|pc| pc.conn.peer_hears_us(now) && !pc.conn.rate_controller().breaker_tripped());
        if heard
            && let Some(p) = self.session.peer_mut(peer)
            && p.interrupted
        {
            p.interrupted = false;
            self.events.push_back(ServerEvent::PeerRestored { peer });
            if let Some(change) = self
                .conns
                .get_mut(&peer)
                .and_then(|pc| pc.quality.set_interrupted(false, now))
            {
                self.events.push_back(quality_event(peer, change));
            }
        }
        let is_player = self
            .session
            .peer(peer)
            .is_some_and(|p| p.role == PeerRole::Player);
        let mut bad = 0u32;
        let mut points = 0u32;
        let police = self.config.inbound.enabled;
        for (channel, bytes) in messages {
            let Some(pc) = self.conns.get_mut(&peer) else {
                return;
            };
            let count = if channel.is_reliable() {
                &mut pc.reliable
            } else {
                &mut pc.unreliable
            };
            *count += 1;
            let over_receive = *count > MAX_PEER_MESSAGES_PER_RECEIVE;
            // The message bucket (ADR-8181): over it the peer is over rate; an unreliable message
            // is dropped, a reliable one still delivered (it cannot be dropped).
            let over_rate = police && !pc.inbound.admit_message(now);
            if over_receive && channel.is_reliable() {
                // A reliable message cannot be dropped, so the peer goes. An unvalidated plain
                // packet never gets here (ADR-10077): what it carries is applied only once its
                // address validated.
                self.totals.inbound_dropped += 1;
                self.remove_for_flood(peer);
                return;
            }
            if !channel.is_reliable() && (over_receive || over_rate) {
                self.totals.inbound_dropped += 1;
                if police {
                    pc.inbound.note_message_dropped();
                    self.totals.over_rate += 1;
                }
                continue;
            }
            let mut r = WireReader::new(&bytes);
            let rejected = match r.u8() {
                Ok(crate::presentation::LANE_PRESENTATION)
                    if is_player && channel == crate::presentation::CONTROL && pc.presentation_capable =>
                {
                    match r.u32().and_then(|id| r.finish().map(|()| id)) {
                        Ok(id) => {
                            if pc.presentation_offer == Some(id)
                                && let Some(gate) = &self.presentation
                            {
                                gate.lock().level.report(peer, id, now);
                            }
                            None
                        }
                        Err(error) => Some((RejectKind::MessageMalformed, error)),
                    }
                }
                Ok(LANE_GAME) => match G::Message::decode(&mut r).and_then(|m| r.finish().map(|()| m)) {
                    Ok(message) => {
                        if let Some(p) = self.session.peer_mut(peer) {
                            p.started = true;
                        }
                        self.events.push_back(ServerEvent::Message {
                            peer,
                            channel,
                            message,
                        });
                        None
                    }
                    Err(e) => Some((RejectKind::MessageMalformed, e)),
                },
                // The whole message is the bundle: bytes after it are an error (ADR-7892).
                Ok(LANE_INPUT) if is_player => {
                    match InputBundle::<G::Input>::decode(&mut r).and_then(|b| r.finish().map(|()| b)) {
                        Ok(bundle) => {
                            if let Some(p) = self.session.peer_mut(peer) {
                                p.started = true;
                            }
                            for (tick, input) in bundle.iter() {
                                self.store_input(peer, tick, input.clone());
                            }
                            None
                        }
                        Err(e @ WireError::TooLong { .. }) => Some((RejectKind::InputTooLong, e)),
                        Err(e) => Some((RejectKind::InputMalformed, e)),
                    }
                }
                // A spectator has no seat: its input is refused undecoded and scored, never
                // dropped for free (spec 120 § 11.2, ADR-7984).
                Ok(LANE_INPUT | LANE_INPUT_RELIABLE) if !is_player => {
                    Some((RejectKind::SpectatorInput, WireError::Invalid("spectator input")))
                }
                // Reliable only: the lane exists for inputs no datagram holds (ADR-7896). On the
                // unreliable channel it is an unknown lane. An input over the cap is fatal like an
                // over-long bundle (`InputTooLong`).
                Ok(LANE_INPUT_RELIABLE) if channel.is_reliable() => {
                    match decode_reliable_input::<G::Input>(&mut r) {
                        Ok((tick, input)) => {
                            if let Some(p) = self.session.peer_mut(peer) {
                                p.started = true;
                            }
                            self.totals.reliable_inputs += 1;
                            self.store_input(peer, tick, input);
                            None
                        }
                        Err(e @ WireError::TooLong { .. }) => Some((RejectKind::InputTooLong, e)),
                        Err(e) => Some((RejectKind::InputMalformed, e)),
                    }
                }
                // The client's clock stamp for the upstream jitter (ADR-8182): exactly a `u32`.
                Ok(LANE_CLOCK) => match r.u32().and_then(|ms| r.finish().map(|()| ms)) {
                    Ok(sent_ms) => {
                        if let Some(pc) = self.conns.get_mut(&peer) {
                            pc.quality.on_stamp(sent_ms, now);
                        }
                        None
                    }
                    Err(e) => Some((RejectKind::MessageMalformed, e)),
                },
                // The answer to the compression offer (ADR-16964): an unknown lane on a server that
                // made none.
                Ok(LANE_COMPRESS_ACCEPT)
                    if channel.is_reliable() && self.config.payload_compression.enabled =>
                {
                    match r.u8().and_then(|version| r.finish().map(|()| version)) {
                        Ok(COMPRESSED_PAYLOAD_VERSION) => {
                            if let Some(pc) = self.conns.get_mut(&peer) {
                                pc.accepts_compressed = true;
                            }
                            None
                        }
                        Ok(_) => Some((
                            RejectKind::MessageMalformed,
                            WireError::Invalid("compression version"),
                        )),
                        Err(e) => Some((RejectKind::MessageMalformed, e)),
                    }
                }
                Ok(_) => Some((RejectKind::UnknownLane, WireError::Invalid("unknown lane"))),
                Err(e) => Some((RejectKind::UnknownLane, e)),
            };
            let Some((kind, error)) = rejected else {
                continue;
            };
            tracing::debug!(target: "regia_net", %peer, kind = kind.as_str(), %error, "message rejected");
            self.raise_rejected(peer, kind, error);
            if kind.is_fatal() {
                // An over-cap field is a protocol violation, as at the connection layer: the sender
                // goes at once, and nothing after it in the record is read (ADR-7892).
                self.totals.malformed += 1 + u64::from(bad);
                self.drop_peer(peer, DisconnectReason::ProtocolError, true);
                return;
            }
            bad += 1;
            points = points.saturating_add(kind.malformed_weight());
        }
        // No packet earns credit (ADR-8181, replacing ADR-7892's record credit): the score leaks
        // with time instead, so bad records mixed with good or empty ones still add up. Each
        // refusal scores its kind's weight (ADR-8606).
        if bad > 0 {
            self.totals.malformed += u64::from(bad);
            self.charge_malformed(peer, points);
        }
    }

    /// Adds `points` to an attributed peer's malformed score; removes it at the limit.
    fn charge_malformed(&mut self, peer: PeerId, points: u32) {
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        if pc
            .inbound
            .charge_malformed(self.now_ms, points, MALFORMED_SCORE_LIMIT)
        {
            self.drop_peer(peer, DisconnectReason::MalformedPacket, true);
        }
    }

    /// One connected peer's inbound policing state (ADR-8181); `None` for an unknown peer.
    pub fn peer_inbound(&self, peer: PeerId) -> Option<PeerInboundStatus> {
        let pc = self.conns.get(&peer)?;
        Some(PeerInboundStatus {
            over_rate_drops: pc.inbound.dropped,
            flood_ms: pc.inbound.flood_ms(),
            malformed_points: pc.inbound.malformed_points(),
        })
    }

    /// The inbound rates in force, with the derived defaults filled in (ADR-8181).
    pub fn inbound_rates(&self) -> InboundRates {
        self.inbound_rates
    }

    fn on_disconnect(&mut self, body: &[u8], from: SocketAddr) {
        let Some((peer, _)) = self.connected_peer(body, from) else {
            return;
        };
        if self.peer_sealed(peer) {
            self.totals.auth_failed += 1;
            return;
        }
        // Clients only ever leave; whatever reason byte they send is reported as `Left`.
        self.drop_peer(peer, DisconnectReason::Left, false);
    }

    fn store_input(&mut self, peer: PeerId, tick: u64, input: G::Input) {
        let server_tick = self.driver.tick();
        let buffer = self.config.input_buffer_ticks.max(1) as u64;
        if tick >= server_tick && tick - server_tick >= buffer {
            self.totals.inputs_too_far_ahead += 1;
            if let Some(pc) = self.conns.get_mut(&peer) {
                pc.inputs_too_far_ahead += 1;
            }
            // Held for the buffer instead of dropped: the acknowledgment of its datagram ends
            // the client's copies of it.
            let window = crate::tick::MAX_UNACKED_INPUTS as u64;
            if tick - server_tick < buffer.saturating_add(window) && self.driver.peers().any(|p| p == peer) {
                let early = self.early_inputs.entry(peer).or_default();
                early.entry(tick).or_insert(input);
                while early.len() > crate::tick::MAX_UNACKED_INPUTS {
                    early.pop_last();
                }
            }
            return;
        }
        if let Some(pc) = self.conns.get_mut(&peer) {
            // Arrival margins of first copies feed the client's input lead (ADR-8077).
            pc.arrivals.record(tick, server_tick, self.now_ms);
        }
        self.driver.push_input(peer, tick, input);
    }

    /// Moves the held early inputs that the input buffer now reaches into it; held inputs for
    /// ticks already simulated are dropped.
    fn admit_early_inputs(&mut self) {
        if self.early_inputs.is_empty() {
            return;
        }
        let tick = self.driver.tick();
        let buffer = self.config.input_buffer_ticks.max(1) as u64;
        let mut due = Vec::new();
        self.early_inputs.retain(|peer, early| {
            *early = early.split_off(&tick);
            while let Some(entry) = early.first_entry() {
                if *entry.key() - tick >= buffer {
                    break;
                }
                let (at, input) = entry.remove_entry();
                due.push((*peer, at, input));
            }
            !early.is_empty()
        });
        for (peer, at, input) in due {
            self.driver.push_input(peer, at, input);
        }
    }

    // Used by the ECS bridge and session adapter only (ADR-8032).
    #[cfg(feature = "ecs")]
    pub(crate) fn max_unreliable_message_bytes(&self, peer: PeerId) -> Option<usize> {
        self.conns
            .get(&peer)
            .map(|pc| pc.conn.max_unreliable_bytes(pc.header_bytes()).saturating_sub(1))
    }

    /// Builds and sends every due packet (messages, acks, keepalives, tick syncs) and releases
    /// conditioner-held datagrams.
    pub fn flush(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("regia_net::server_flush").entered();
        self.advance_clock(now_ms);
        self.stamp_unix_clock();
        let now = self.now_ms;
        let tick = self.driver.tick();
        let hold_tick = self.hold_tick();
        if let Some(gate) = &self.presentation {
            let offer = gate.lock().level.pending();
            if let Some(id) = offer {
                for (peer, pc) in &mut self.conns {
                    if pc.presentation_capable
                        && pc.presentation_offer != Some(id)
                        && self
                            .session
                            .peer(*peer)
                            .is_some_and(|p| p.role == PeerRole::Player)
                        && pc
                            .conn
                            .send(
                                crate::presentation::CONTROL,
                                crate::presentation::packet(id),
                                pc.header_bytes(),
                            )
                            .is_ok()
                    {
                        pc.presentation_offer = Some(id);
                    }
                }
            }
        }
        self.share_uplink(now);
        let mut order = std::mem::take(&mut self.flush_order);
        let losing = self.conns.iter().map(|(id, pc)| {
            (
                *id,
                pc.conn.rate_controller().loss_fraction() >= crate::cc::LOSS_CUT,
            )
        });
        // A crowd's tail (ADR-10614): the shared uplink's own test for readings that are the
        // host's (ADR-10097).
        let crowd = self.uplink.is_some()
            && self
                .conns
                .values()
                .filter(|pc| pc.conn.rate_controller().delivery_bytes_per_second() > 0.0)
                .count()
                >= crate::cc::UPLINK_CROWD_PEERS;
        flush_order(losing, crowd, &mut order);
        if let Some(limit) = self.config.flush_budget.limit() {
            for peer in &order {
                self.prepare_flush(*peer, now, tick, hold_tick);
            }
            self.send_within_budget(&order, now, limit);
            for peer in &order {
                self.settle_flush(*peer, now);
            }
        } else {
            for peer in &order {
                if let Some(addr) = self.prepare_flush(*peer, now, tick, hold_tick) {
                    self.transmit_due(*peer, addr, now, None);
                    self.settle_flush(*peer, now);
                }
            }
        }
        self.flush_order = order;
        for (bytes, dest) in self.conditioner.release_due(now) {
            self.write_socket(&bytes, dest);
        }
    }

    /// The part of a flush before `peer`'s packets are built: grades the link, queues the tick sync
    /// and the feedback that are due, and moves held spectator messages on. Returns where the peer's
    /// packets go; `None` for a peer that is gone.
    fn prepare_flush(&mut self, peer: PeerId, now: u64, tick: u64, hold_tick: u64) -> Option<SocketAddr> {
        let pc = self.conns.get_mut(&peer)?;
        let (addr, role) = self.session.peer(peer).map(|p| (p.addr, p.role))?;
        // A spectator's clock runs on the delayed timeline (wire 7 N-27, ADR-11576).
        let sync_tick = match role {
            PeerRole::Player => tick,
            PeerRole::Spectator => tick.saturating_sub(u64::from(self.config.spectator_delay_ticks)),
        };
        let inputs = pc.arrivals.active().then(|| {
            let (late, missing) = pc.arrivals.totals();
            InputTotals {
                server_tick: tick,
                late,
                missing,
                graded_missing: pc.arrivals.live_missing_total(),
                margin_p5: pc.last_feedback.map_or(0, |f| f.margin_p5),
            }
        });
        if let Some(change) = pc.quality.sample(now, &mut pc.conn, inputs, None) {
            self.events.push_back(quality_event(peer, change));
        }
        pc.conn
            .limit_packet_bytes(self.socket.max_datagram_size(addr), pc.header_bytes());
        let tick_ms = 1000.0 / f64::from(self.config.tick_rate_hz.max(1));
        let recovery_sync_due = pc.slow_syncs >= 2
            && pc
                .last_sync_ms
                .zip(pc.last_sync_tick)
                .is_some_and(|(t, prev_tick)| {
                    let dt_ms = now.saturating_sub(t) as f64;
                    let d_ticks = sync_tick.saturating_sub(prev_tick);
                    d_ticks >= 3
                        && dt_ms >= 2.0 * tick_ms
                        && (d_ticks as f64 * tick_ms) / dt_ms >= 1.0 - crate::feedback::CLOCK_SLEW
                });
        if recovery_sync_due
            || pc
                .last_sync_ms
                .is_none_or(|t| now.saturating_sub(t) >= self.config.tick_sync_interval_ms)
        {
            let mut w = WireWriter::with_capacity(15);
            w.u8(LANE_TICK_SYNC);
            w.u64(sync_tick);
            // The server's clock stamp for the client's downstream jitter (ADR-8182).
            w.u32(now as u32);
            // The tick timeline after a skip (ADR-14597). Absent until the first one, so a
            // server that never skips sends the same thirteen bytes as before; clients that
            // predate it read no further than the stamp.
            let offers = self.config.payload_compression.enabled;
            if self.timeline.is_some() || offers {
                w.u8(self.timeline.unwrap_or(0));
            }
            // The compression offer (ADR-16964) on every sync, so one lost sync loses nothing. A
            // client that predates it reads no further than the timeline.
            if offers {
                w.u8(COMPRESSED_PAYLOAD_VERSION);
            }
            // Cannot exceed the unreliable limit: fifteen bytes.
            let header_bytes = pc.header_bytes();
            if let Some((id, _)) = pc.pending_sync.take() {
                pc.conn.cancel_essential(id);
            }
            pc.pending_sync = pc
                .conn
                .queue_unreliable(w.finish(), header_bytes, true)
                .ok()
                .map(|id| (id, sync_tick));
            if pc.arrivals.active() {
                queue_feedback(pc, tick, now, self.config.input_buffer_ticks);
            }
        } else if pc.arrivals.urgent_due(tick) {
            // A late or missing input: tell the client now, not at the next sync (§ 6.4).
            queue_feedback(pc, tick, now, self.config.input_buffer_ticks);
        }
        release_held(pc, hold_tick, &mut self.spectators);
        Some(addr)
    }

    /// The part of a flush after `peer`'s packets left: forgets the control messages they carried
    /// and publishes the link's counters.
    fn settle_flush(&mut self, peer: PeerId, now: u64) {
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        if pc.pending_feedback.is_some_and(|id| pc.conn.was_packed(id)) {
            pc.pending_feedback = None;
        }
        if let Some((id, sync_tick)) = pc.pending_sync
            && pc.conn.was_packed(id)
        {
            if let (Some(prev_ms), Some(prev_tick)) = (pc.last_sync_ms, pc.last_sync_tick) {
                let tick_ms = 1000.0 / f64::from(self.config.tick_rate_hz.max(1));
                let dt_ms = now.saturating_sub(prev_ms) as f64;
                let d_ticks = sync_tick.saturating_sub(prev_tick);
                // A stationary tick over a full sync interval is a complete stall.
                if dt_ms > 0.0 {
                    let rate = (d_ticks as f64 * tick_ms) / dt_ms;
                    let rate_upper = ((d_ticks as f64 + 1.0) * tick_ms) / dt_ms;
                    if rate < crate::feedback::CLOCK_RATE_SLOW_THRESHOLD
                        && rate_upper < 1.0 - crate::feedback::CLOCK_SLEW
                    {
                        pc.slow_syncs = pc.slow_syncs.saturating_add(1);
                    } else {
                        pc.slow_syncs = 0;
                    }
                } else {
                    pc.slow_syncs = 0;
                }
            }
            pc.last_sync_ms = Some(now);
            pc.last_sync_tick = Some(sync_tick);
            pc.pending_sync = None;
        }
        if let Some(p) = self.session.peer_mut(peer) {
            p.link = pc.conn.stats();
        }
    }

    /// Sends what is due to the peers put off before, then to `peers`, within what the flush
    /// budget's current window has left (`limit` bytes per window). Each peer gets an even part
    /// of what is left when its turn comes, at least one packet, so a part one peer leaves unused
    /// goes to those behind it; a second round hands out what remains. The peers that still wait
    /// lead the next window, those that sent nothing first.
    fn send_within_budget(&mut self, peers: &[PeerId], now: u64, limit: usize) -> usize {
        self.flush_meter.roll(now, &self.config.flush_budget);
        let mut queue = self.flush_meter.take_waiting();
        let first: std::collections::BTreeSet<PeerId> = queue.iter().copied().collect();
        queue.extend(peers.iter().copied().filter(|peer| !first.contains(peer)));
        let mut polled = 0;
        let mut unserved = Vec::new();
        let mut partly = Vec::new();
        for round in 0..2 {
            let turns = queue.len();
            for (turn, peer) in queue.drain(..).enumerate() {
                let Some(addr) = self.session.peer(peer).map(|p| p.addr) else {
                    continue;
                };
                let Some(packet) = self.conns.get(&peer).map(|pc| pc.conn.packet_bytes()) else {
                    continue;
                };
                let left = self.flush_meter.left(limit);
                if left < packet {
                    if round == 0 {
                        unserved.push(peer);
                    } else {
                        partly.push(peer);
                    }
                    continue;
                }
                let share = (left / (turns - turn)).max(packet);
                let mut allowance = Allowance::new(share);
                self.transmit_due(peer, addr, now, Some(&mut allowance));
                self.flush_meter.charge(allowance.sent);
                polled += usize::from(round == 0);
                if allowance.deferred {
                    partly.push(peer);
                }
            }
            if round == 0 {
                queue = std::mem::take(&mut partly);
            }
        }
        unserved.append(&mut partly);
        self.flush_meter.put_off(unserved);
        polled
    }

    /// Polls `peer`'s connection at `now` and sends what it builds to `addr`: sealed when the
    /// link is, with the mirror copy to a candidate path (ADR-8422). With an `allowance`, a packet
    /// that does not fit it is put off before it is sealed, so it costs no sealing nonce.
    fn transmit_due(
        &mut self,
        peer: PeerId,
        addr: SocketAddr,
        now: u64,
        mut allowance: Option<&mut Allowance>,
    ) {
        let Some(pc) = self.conns.get_mut(&peer) else {
            return;
        };
        let reserved = [0; SEALED_RESERVED_HEADER_BYTES];
        let plain_header = connected_header(PacketKind::Payload, pc.token);
        let header: &[u8] = if pc.link.is_some() {
            &reserved
        } else {
            &plain_header
        };
        let path = &mut pc.path;
        pc.conn.poll_transmit(now, header, |packet| {
            // The reserved header covers the whole seal, so this is the datagram's size.
            if let Some(allowance) = allowance.as_deref_mut()
                && !allowance.covers(packet.len())
            {
                allowance.deferred = true;
                return Err(crate::socket::TxRefused::Deferred);
            }
            let bytes = if let Some(link) = pc.link.as_mut() {
                match link.seal(SealedKind::Payload, &packet[SEALED_RESERVED_HEADER_BYTES..]) {
                    Ok(bytes) => {
                        self.totals.sealed_out += 1;
                        bytes
                    }
                    Err(error) => {
                        tracing::warn!(target: "regia_net", peer = %peer, %error, "seal failed");
                        return Err(crate::socket::TxRefused::TooLarge(
                            self.socket.max_datagram_size(addr),
                        ));
                    }
                }
            } else {
                packet
            };
            // The validated path went silent while a candidate sends: a copy goes there too,
            // within three times what it sent (ADR-8422; RFC 9000 §§ 8.1, 9.3).
            let mirror = path.mirror_target(bytes.len()).map(|to| (to, bytes.clone()));
            let sent = bytes.len();
            crate::socket::transmit_packet(
                &mut self.socket,
                &mut self.conditioner,
                &mut self.totals,
                bytes,
                addr,
                now,
            )?;
            if let Some(allowance) = allowance.as_deref_mut() {
                allowance.take(sent);
            }
            // A copy the flush budget has no room for is left out: the packet itself has left.
            let mirror = mirror.filter(|(_, copy)| allowance.as_deref().is_none_or(|a| a.covers(copy.len())));
            if let Some((to, copy)) = mirror {
                if let Some(allowance) = allowance.as_deref_mut() {
                    allowance.take(copy.len());
                }
                path.mirrored(to, copy.len());
                self.totals.path_mirrored += 1;
                // A copy the socket refuses changes nothing on the validated path.
                let _ = crate::socket::transmit_packet(
                    &mut self.socket,
                    &mut self.conditioner,
                    &mut self.totals,
                    copy,
                    to,
                    now,
                );
            }
            Ok(())
        });
    }

    /// When the next held tail of a burst of any peer may leave (ADR-12283): a host that set
    /// [`NetServer::set_spread_unreliable`] calls [`NetServer::release_spread`] then, between its
    /// ticks. It is also when the peers that [`ServerConfig::flush_budget`] put off may send again,
    /// whether or not the host spreads bursts. `None` when nothing is held.
    pub fn next_spread_release_ms(&self) -> Option<u64> {
        self.conns
            .values()
            .filter_map(|pc| pc.conn.spread_release_ms())
            .chain(self.flush_meter.release_ms(&self.config.flush_budget))
            .min()
    }

    /// Sends the held tails of bursts that are due at `now_ms` (ADR-12283). Only the connections
    /// whose release has come are polled, so every other peer keeps the once-a-tick rhythm its
    /// pacer is tuned for (a burst of one tick per flush, spec 120 § 4.2 item 7). The peers the
    /// flush budget put off are polled too once its window has ended. Returns the number of
    /// connections polled.
    pub fn release_spread(&mut self, now_ms: u64) -> usize {
        let _span = tracing::trace_span!("regia_net::server_release_spread").entered();
        self.advance_clock(now_ms);
        let now = self.now_ms;
        let due: Vec<PeerId> = self
            .conns
            .iter()
            .filter(|(_, pc)| pc.conn.spread_release_ms().is_some_and(|at| at <= now))
            .map(|(peer, _)| *peer)
            .collect();
        if let Some(limit) = self.config.flush_budget.limit() {
            let waiting = self
                .flush_meter
                .release_ms(&self.config.flush_budget)
                .is_some_and(|at| at <= now);
            let mut polled = 0;
            if waiting || !due.is_empty() {
                let mut touched = self.flush_meter.waiting().to_vec();
                touched.extend(&due);
                polled = self.send_within_budget(&due, now, limit);
                for peer in touched {
                    self.settle_flush(peer, now);
                }
            }
            for (bytes, dest) in self.conditioner.release_due(now) {
                self.write_socket(&bytes, dest);
            }
            return polled;
        }
        let mut polled = 0;
        for peer in due {
            let Some(addr) = self.session.peer(peer).map(|p| p.addr) else {
                continue;
            };
            self.transmit_due(peer, addr, now, None);
            polled += 1;
            if let (Some(pc), Some(p)) = (self.conns.get(&peer), self.session.peer_mut(peer)) {
                p.link = pc.conn.stats();
            }
        }
        for (bytes, dest) in self.conditioner.release_due(now) {
            self.write_socket(&bytes, dest);
        }
        polled
    }

    /// Splits the shared uplink among the peers (spec 120 § 4.2 item 8): each peer's pacing rate
    /// is capped at `min(its own target, its weighted max-min share)`.
    fn share_uplink(&mut self, now: u64) {
        let Some(uplink) = self.uplink.as_mut() else {
            return;
        };
        let mut blocks = Vec::with_capacity(self.conns.len());
        let peers: Vec<crate::cc::UplinkPeer> = self
            .conns
            .iter()
            .map(|(id, pc)| {
                let c = pc.conn.rate_controller();
                let info = self.session.peer(*id);
                let spectator = info.is_some_and(|p| p.role == PeerRole::Spectator);
                // One witness of the host queue per address block (ADR-8883): the connections
                // of one machine count once. A relay's address carries many players, so each
                // relayed peer (and one with no address) is its own /64, named by its id inside
                // the IANA-reserved 100::/8, which no client address can share.
                let block = match info.map(|p| p.addr.ip()) {
                    Some(ip) if !self.relay_ips.contains(&ip.to_canonical()) => {
                        crate::addr_block::AddrBlock::of(ip)
                    }
                    _ => crate::addr_block::AddrBlock::of(std::net::IpAddr::V6(std::net::Ipv6Addr::from(
                        (0x0100_u128 << 112) | (u128::from(id.0) << 64),
                    ))),
                };
                blocks.push(block);
                // The uplink carries every packet's headers too (ADR-10097): the peers' rates
                // go in as rates on the wire, and each share comes back as one.
                let wire = pc.conn.wire_bytes_per_body_byte();
                crate::cc::UplinkPeer {
                    target: f64::from(c.target_bytes_per_second()) * wire,
                    delivery: c.delivery_bytes_per_second() * wire,
                    queue_ms: c.queue_delay_ms(),
                    weight: if spectator { 0.25 } else { 1.0 },
                    loss: c.loss_fraction(),
                    starved: pc.conn.unanswered_ms(now) >= pc.conn.starved_after_ms(),
                }
            })
            .collect();
        let untargeted = uplink.target_bytes_per_second().is_none();
        let shares = uplink.update_by_block(now, &peers, &blocks);
        let limited = uplink.target_bytes_per_second().is_some();
        // The aggregate's first target (ADR-10614): until now nothing held the peers' sum under
        // the uplink, so the loss a crowd's peers read was the host's queue overflowing (all of
        // it on the peers flushed last). The aggregate answers that queue from here on: each
        // peer's own loss cut of it is given back, and its share caps what it sends. With fewer
        // than `UPLINK_CROWD_PEERS` delivering peers the loss is often their own links' (as for
        // the host's readings, ADR-10097), and their cuts stand: forgiven, congested/8 on a
        // listen server put 12 of 300 s over a client's 256 kbit/s downlink instead of 1.
        let delivering = peers.iter().filter(|p| p.delivery > 0.0).count();
        let first_target = untargeted && limited && delivering >= crate::cc::UPLINK_CROWD_PEERS;
        let mut forgiven = 0usize;
        for (pc, share) in self.conns.values_mut().zip(shares) {
            if first_target && pc.conn.forgive_host_loss() {
                forgiven += 1;
            }
            let wire = pc.conn.wire_bytes_per_body_byte();
            pc.conn.set_rate_cap(limited.then_some(share / wire));
            // Whether or not the aggregate limits now, this server's peers share one uplink:
            // none earns excess allowance (ADR-10063). While it limits, their own cuts keep
            // reading the round (ADR-8859). Until the uplink has shown a queue it is not their
            // bottleneck: a queue a peer reads is its own link's, and the peer's controller reads
            // it as a dedicated server's would (ADR-10889; PO-271: congested/8 on a listen server
            // had a client's downlink over its cap on the gate seed with every peer read as
            // shared, and none without).
            pc.conn.set_shared_uplink(true);
            pc.conn.set_uplink_limited(limited);
        }
        if first_target {
            tracing::debug!(
                target: "regia_net",
                forgiven,
                aggregate = uplink.target_bytes_per_second(),
                "shared uplink took its first target"
            );
        }
    }

    /// The shared uplink's aggregate target, bytes per second (`None` when the server has no
    /// shared uplink or it has not seen a queue yet).
    pub fn uplink_target_bytes_per_second(&self) -> Option<u32> {
        self.uplink.as_ref()?.target_bytes_per_second()
    }

    /// Bytes per second the game may spend on `peer` now (spec 120 § 4.2 item 9): the rate
    /// controller's allowance after the essential class. `None` for an unknown peer or with the
    /// controller off.
    pub fn send_allowance(&self, peer: PeerId) -> Option<u32> {
        self.conns.get(&peer)?.conn.send_allowance_bytes_per_second()
    }

    /// Transport-layer slow-seat health signals for `peer` to feed into host replication
    /// (`ServerReplication::update_seat_transport` or `ExternalReplication::update_seat_transport`,
    /// ADR-17190). `None` for an unknown peer.
    #[must_use]
    pub fn seat_transport_sample(
        &self,
        peer: PeerId,
        base_rate_bytes: u32,
    ) -> Option<crate::slow_seat::SeatTransportSample> {
        let conn = &self.conns.get(&peer)?.conn;
        let stats = conn.stats();
        Some(crate::slow_seat::SeatTransportSample {
            rtt_ms: stats.rtt_ms,
            ack_interval_ms: stats.ack_interval_ms,
            ack_interval_max_ms: stats.ack_interval_max_ms,
            credit_limited_ms: stats.credit_limited_ms,
            send_allowance_bps: conn.send_allowance_bytes_per_second(),
            base_rate_bytes,
        })
    }

    /// True while `peer`'s sender is still in its first flight (ADR-10156, opt-in; ADR-10200):
    /// the path has not answered yet, and [`Self::send_allowance`] is the essential
    /// floor's rate by design, not a measurement of the path. `false` for an unknown peer.
    pub fn in_first_flight(&self, peer: PeerId) -> bool {
        self.conns
            .get(&peer)
            .is_some_and(|c| c.conn.rate_controller().first_flight())
    }

    /// What one reliable stream of `peer`'s link holds now: fragments not yet acknowledged, the
    /// flow-control credit, the stall clock. `None` for an unknown peer or a stream the link does
    /// not declare. The successor journal reads the bulk stream's row to send one payload at a
    /// time (ADR-8853).
    pub fn stream_status(
        &self,
        peer: PeerId,
        stream: crate::connection::StreamId,
    ) -> Option<crate::connection::StreamStatus> {
        self.conns.get(&peer)?.conn.stream_status(stream)
    }

    /// When the pacer lets the next waiting packet to any peer leave: the host may call
    /// [`NetServer::flush`] again then instead of waiting for the next tick (spec 120 § 4.2
    /// item 7), or the flush budget's next window when peers wait for it. `None` when nothing
    /// waits.
    pub fn next_send_at_ms(&self) -> Option<u64> {
        self.conns
            .values()
            .filter_map(|pc| pc.conn.next_send_at_ms(self.now_ms))
            .chain(self.flush_meter.release_ms(&self.config.flush_budget))
            .min()
    }

    /// Says whether the host calls [`NetServer::release_spread`] at
    /// [`NetServer::next_spread_release_ms`], between its ticks. With `true`, every connection,
    /// current and future, may spread its ordinary unreliable datagrams over their lifetime when
    /// its path loses the tail of a back-to-back burst, as a drop-tail queue that another flow
    /// keeps full does (ADR-12283, [`Connection::set_spread_unreliable`]); the held datagrams leave
    /// at those calls. `false` (the default) for a host that only flushes once a tick.
    pub fn set_spread_unreliable(&mut self, on: bool) {
        if self.spread_unreliable == on {
            return;
        }
        self.spread_unreliable = on;
        for pc in self.conns.values_mut() {
            pc.conn.set_spread_unreliable(on);
        }
    }

    /// The host's answer to [`NetServer::set_spread_unreliable`].
    pub fn spread_unreliable(&self) -> bool {
        self.spread_unreliable
    }

    /// [`NetServer::receive`] then [`NetServer::flush`]. A late ticket refusal is applied between
    /// the two, so the goodbye goes out in the same flush.
    pub fn update(&mut self, now_ms: u64) {
        self.receive(now_ms);
        self.flush(now_ms);
    }

    // The session adapter supplies gameplay readiness; keepalives and Hello do not end grace.
    // The session drivers (`NetSession` and `session::driver`) call it.
    pub(crate) fn set_started(&mut self, peer: PeerId, started: bool) {
        if let Some(p) = self.session.peer_mut(peer) {
            p.started = started;
        }
    }

    /// Kicks peers whose store hook reported a late refusal, and ends the resume hold of a
    /// dormant player whose ticket the store refused. Runs at the end of every
    /// [`Self::receive`].
    fn apply_ticket_refusals(&mut self) {
        let Some(hook) = &self.ticket_check else {
            return;
        };
        let refused = hook.take_refusals();
        if refused.is_empty() {
            return;
        }
        let held = |ticket: &Option<Vec<u8>>| {
            ticket
                .as_ref()
                .is_some_and(|ticket| refused.iter().any(|row| row == ticket))
        };
        let peers: Vec<PeerId> = self
            .conns
            .iter()
            .filter(|(_, pc)| held(&pc.store_ticket))
            .map(|(id, _)| *id)
            .collect();
        let dormant: Vec<PeerId> = self
            .dormant
            .iter()
            .filter(|(_, d)| held(&d.store_ticket))
            .map(|(id, _)| *id)
            .collect();
        for peer in peers {
            self.drop_peer(peer, DisconnectReason::Kicked, true);
        }
        for peer in dormant {
            self.end_dormancy(peer, DisconnectReason::Kicked);
        }
    }

    /// The `net.status` view of this server.
    pub fn status(&self) -> NetStatus {
        NetStatus {
            role: "server".into(),
            password_required: Some(!self.gate.is_open()),
            interrupted: self.session.peers().any(|p| p.interrupted),
            state: if self.closed {
                "closed".into()
            } else {
                "listening".into()
            },
            local_addr: self.local_addr().map(|a| a.to_string()),
            remote_addr: None,
            peer_id: None,
            tick: self.driver.tick(),
            tick_rate_hz: self.config.tick_rate_hz,
            peer_count: self.session.len(),
            max_peers: self.session.max_peers(),
            conditioner: self.conditioner.config().clone(),
            conditioner_stats: self.conditioner.stats(),
            totals: self.totals,
            link: None,
            crypto: self.crypto_status(),
            version_mismatch: self.version_mismatch.clone(),
            refusal: self.last_refusal,
            input_timing: None,
            reconnect: None,
            streams: Vec::new(),
            socket: self.socket.socket_report(),
            resume_refusals: ResumeRefusal::ALL
                .iter()
                .filter(|why| self.resume_refusals[why.index()] > 0)
                .map(|why| (why.as_str().to_owned(), self.resume_refusals[why.index()]))
                .collect(),
            quality: None,
            spectators: Some(self.spectator_status()),
            password_backoff: (!self.gate.is_open()).then(|| self.password_backoff_status()),
            tick_timeline: self.timeline,
            local_seat: self.local_seat_status(),
            tables: Some(self.tables()),
            flush_budget: self.flush_meter.status(&self.config.flush_budget),
            payload_compression: self
                .config
                .payload_compression
                .enabled
                .then(|| PayloadCompressionStatus {
                    min_bytes: self.config.payload_compression.min_bytes,
                    peers: self.conns.values().filter(|pc| pc.accepts_compressed).count(),
                    stats: self.compression,
                    ratio: self.compression.ratio(),
                }),
        }
    }

    /// The sizes of this server's per-peer and per-source tables (`net.status` `tables`): for
    /// checking that a peer that left, cleanly or by silence, leaves no row behind once its holds
    /// end.
    pub fn tables(&self) -> ServerTables {
        ServerTables {
            connections: self.conns.len(),
            tokens: self.tokens.len(),
            session_peers: self.session.len(),
            session_reserved: self.session.reserved().count(),
            driver_peers: self.driver.peers().count(),
            early_inputs: self.early_inputs.len(),
            send_governor: self.governor.len(),
            dormant: self.dormant.len(),
            address_holds: self.address_holds.len(),
            hold_claims: self.hold_claims.len(),
            pending_handshakes: self.pending.len(),
            pending_resumes: self.resumes.len(),
            admitted_nonces: self.admitted.len(),
            rejection_rows: self.rejections_by_peer.len(),
            answer_prefixes: self.answer_governor.prefixes(),
            deferred_key_inits: self.deferred_key_inits.len(),
        }
    }

    /// Counts the spectator delay in `tick` from now on instead of the tick driver's: a lockstep
    /// host steps its own frames and never advances the driver, so it passes its tick
    /// ([`LockstepHost::tick`](crate::lockstep::LockstepHost::tick)) every pass, before it sends.
    /// A message to a spectator then leaves [`ServerConfig::spectator_delay_ticks`] of these ticks
    /// after it was sent (N-27, ADR-11576). The clock never runs backward: a smaller `tick` than
    /// the last is ignored.
    pub fn set_spectator_tick(&mut self, tick: u64) {
        self.spectator_tick = Some(self.spectator_tick.map_or(tick, |t| t.max(tick)));
    }

    /// The spectator side of this server (wire 7 N-27, ADR-11576), as `net.status` reports it in
    /// `spectators`.
    pub fn spectator_status(&self) -> crate::spectator::SpectatorStatus {
        let held = || self.conns.values().filter_map(|pc| pc.delay.as_deref());
        crate::spectator::SpectatorStatus {
            connected: self.session.spectator_count(),
            max_spectators: self.session.max_spectators().unwrap_or(0),
            delay_ticks: self.config.spectator_delay_ticks,
            refused_full: self.spectators.refused_full,
            held_messages: held().map(|d| d.len()).sum(),
            held_bytes: held().map(|d| d.bytes()).sum(),
            released: self.spectators.released,
            shed: self.spectators.shed,
            refused: self.spectators.refused,
        }
    }

    fn crypto_status(&self) -> CryptoStatus {
        let sealed_peers = self.conns.values().filter(|pc| pc.link.is_some()).count();
        CryptoStatus {
            mode: self.config.crypto.as_str().into(),
            suite: NOISE_PATTERN.into(),
            server_key: self.server_key().map(|k| k.to_string()),
            pinned: false,
            sealed: sealed_peers > 0 && sealed_peers == self.conns.len(),
            sealed_peers,
            rekeys: self
                .conns
                .values()
                .filter_map(|pc| pc.link.as_ref())
                .map(|link| link.rekeys())
                .sum(),
        }
    }

    /// One peer's connection quality (spec 120 § 13.1, ADR-8182); `None` for an unknown peer.
    pub fn peer_quality(&self, peer: PeerId) -> Option<PeerQuality> {
        self.conns.get(&peer).map(|pc| pc.quality.quality())
    }

    /// Row counts of the per-connection tables (`net.stats` `tables`): every count follows the
    /// live and held peers, never the total of joins a long run has seen. A count that keeps
    /// growing across join and leave churn is a leak.
    pub fn table_sizes(&self) -> TransportTables {
        TransportTables {
            conns: self.conns.len(),
            session_peers: self.session.len(),
            tick_peers: self.driver.peers().count(),
            tokens: self.tokens.len(),
            handshakes: self.pending.len(),
            early_inputs: self.early_inputs.len(),
            send_governors: self.governor.len(),
            dormant: self.dormant.len(),
            hold_claims: self.hold_claims.len(),
            address_holds: self.address_holds.len(),
            resumes: self.resumes.len(),
            admitted_nonces: self.admitted.rows.len(),
            password_backoff: self.password_failures.len(),
            events: self.events.len(),
            reassembly_bytes: self.reassembly.used(),
        }
    }

    /// The `net.peers` rows.
    pub fn peer_rows(&self) -> Vec<PeerRow> {
        self.session
            .peers()
            .map(|p| {
                let health = self.session.health(p.id, self.now_ms);
                PeerRow {
                    id: p.id.0,
                    name: p.name.clone(),
                    role: p.role.as_str().into(),
                    addr: if self.session.is_local(p.id) {
                        "local".into()
                    } else {
                        p.addr.to_string()
                    },
                    rtt_ms: p.link.rtt_ms,
                    jitter_ms: p.link.jitter_ms,
                    loss_fraction: p.link.loss_fraction,
                    silent_ms: health.map_or(0, |h| h.silent_ms),
                    flagged: health.is_some_and(|h| h.flagged),
                    interrupted: p.interrupted,
                    missed_input_ticks: p.missed_input_ticks,
                    inputs_too_far_ahead: self.conns.get(&p.id).map_or(0, |pc| pc.inputs_too_far_ahead),
                    input_feedback: self.conns.get(&p.id).and_then(|pc| pc.last_feedback),
                    grade: self
                        .conns
                        .get(&p.id)
                        .map_or(LinkGrade::Good, |pc| pc.quality.quality().grade),
                    quality: self.conns.get(&p.id).map(|pc| pc.quality.quality()),
                    link: p.link,
                    sealed: self.peer_sealed(p.id),
                    rebinds: self.conns.get(&p.id).map_or(0, |pc| pc.rebinds),
                    rebinds_refused: self.conns.get(&p.id).map_or(0, |pc| pc.rebinds_refused),
                    path_candidate: self
                        .conns
                        .get(&p.id)
                        .and_then(|pc| pc.path.newest())
                        .map(|a| a.to_string()),
                    path_probes: self.conns.get(&p.id).map_or(0, |pc| pc.path.probes),
                    path_mirrored: self.conns.get(&p.id).map_or(0, |pc| pc.path.mirrored),
                    inbound: self.peer_inbound(p.id).unwrap_or_default(),
                    streams: self
                        .conns
                        .get(&p.id)
                        .map_or_else(Vec::new, |pc| pc.conn.stream_statuses()),
                    compression: self
                        .conns
                        .get(&p.id)
                        .filter(|pc| pc.accepts_compressed)
                        .map(|pc| pc.compression),
                    seat_health: crate::slow_seat::SeatHealth {
                        ack_interval_ms: p.link.ack_interval_ms,
                        ack_interval_max_ms: p.link.ack_interval_max_ms,
                        credit_limited_ms: p.link.credit_limited_ms,
                        ..crate::slow_seat::SeatHealth::default()
                    },
                }
            })
            .collect()
    }

    /// Overlay data for a HUD.
    pub fn overlay(&self) -> DiagnosticsOverlay {
        DiagnosticsOverlay::new(self.status(), self.peer_rows())
    }

    /// Publishes this server into the agent bridge under `label` and applies a pending
    /// `net.conditioner_set` or `net.password_set` request for it.
    pub fn publish(&mut self, label: &str, state: &mut NetAgentState) {
        if let Some(password) = state.take_password_for(label) {
            self.set_password(password);
        }
        if let Some(config) = state.take_conditioner_for(label) {
            tracing::info!(target: "regia_net", label, "conditioner changed by the agent");
            self.set_conditioner(config);
        }
        state.publish(
            label,
            EndpointReport {
                status: self.status(),
                peers: self.peer_rows(),
                rejections: self.rejections_by_peer.rows(),
            },
        );
        if let Some(gate) = &self.presentation {
            state.publish_presentation(label, gate.status());
        }
        state.publish_peer_silence(
            label,
            self.session
                .peers()
                .map(|peer| crate::status::PeerSilence {
                    peer: peer.id,
                    timeout: self.peer_timeout(peer.id),
                    effective: self.session.peer_silence_policy(peer.id),
                })
                .collect(),
        );
    }
}

/// The order a flush serves the peers in (ADR-10614), into `order`: peer id order, except that
/// on a shared uplink with a crowd of [`crate::cc::UPLINK_CROWD_PEERS`] or more delivering peers
/// (`crowd`) the peers losing [`crate::cc::LOSS_CUT`] or more of their packets go first, each
/// group in id order. The host's uplink queue takes a flush's packets in the order they are
/// written, and a full drop-tail queue drops the end of that burst, so in a fixed order the same
/// peers lost nearly every packet flush after flush while the median peer lost none and the
/// shared uplink read no loss (listen-uplink/64, seed 180: the last client to join lost half its
/// packets for 3.5 s with the aggregate in force, 56 ticks without a snapshot). Served first,
/// a losing peer's packets enter the queue at the head; the order stays fixed while nobody loses,
/// so no peer's position in the burst (up to the burst's 28 ms on that uplink) moves under its
/// round-trip readings. Rotating the order every flush moved every peer's position and read as
/// a standing queue on most peers (the aggregate cut, 2.35 to 1.54 MB/s). With fewer peers the
/// loss is often their own links' (congested/8 on a listen server): moving them to the head
/// only moved their round trips, and 19 of 300 s went over a client's downlink instead of 1.
///
/// `peers` yields each peer in id order with whether it is losing.
fn flush_order(peers: impl Iterator<Item = (PeerId, bool)> + Clone, crowd: bool, order: &mut Vec<PeerId>) {
    order.clear();
    if !crowd {
        order.extend(peers.map(|(id, _)| id));
        return;
    }
    order.extend(peers.clone().filter(|&(_, losing)| losing).map(|(id, _)| id));
    order.extend(peers.filter(|&(_, losing)| !losing).map(|(id, _)| id));
}

fn quality_event<G: NetGame>(peer: PeerId, change: GradeChange) -> ServerEvent<G> {
    ServerEvent::QualityChanged {
        peer,
        from: change.from,
        to: change.to,
    }
}

/// Queues one [`LinkFeedback`] for `pc` on the essential unreliable class, replacing an unsent
/// one (ADR-8077).
fn queue_feedback(pc: &mut PeerConn, tick: u64, now: u64, input_buffer_ticks: usize) {
    let fb = pc.arrivals.feedback(
        tick,
        now,
        pc.inputs_too_far_ahead,
        input_buffer_ticks,
        pc.quality.quality().loss_recv,
    );
    let mut w = WireWriter::with_capacity(1 + crate::feedback::LINK_FEEDBACK_BYTES);
    w.u8(LANE_LINK_FEEDBACK);
    fb.encode(&mut w);
    let header_bytes = pc.header_bytes();
    if let Some(id) = pc.pending_feedback.take() {
        pc.conn.cancel_essential(id);
    }
    pc.pending_feedback = pc.conn.queue_unreliable(w.finish(), header_bytes, true).ok();
    pc.last_feedback = Some(fb);
}

mod local_seat;
pub use local_seat::{LOCAL_SEAT_INBOX_MESSAGES, LocalSeatError};

#[cfg(test)]
#[path = "server_backoff_tests.rs"]
mod backoff_tests;

#[cfg(test)]
#[path = "server_abuse_tests.rs"]
mod abuse_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientConfig, NetClient};
    use crate::handshake::connected_header;
    use crate::socket::{LoopbackNet, LoopbackSocket};
    use crate::wire::WireError;

    #[derive(Debug, Clone, Copy)]
    struct Mini;

    #[derive(Debug, Clone, PartialEq)]
    struct Bytes(Vec<u8>);

    impl NetCodec for Bytes {
        fn encode(&self, w: &mut WireWriter) {
            self.0.encode(w);
        }
        fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
            Ok(Self(Vec::<u8>::decode(r)?))
        }
    }

    impl NetGame for Mini {
        const GAME_ID: &'static str = "server-tests";
        const PROTOCOL_VERSION: u32 = 1;
        type JoinData = ();
        type Input = u8;
        type Message = Bytes;
    }

    fn addr(last: u8, port: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, last], port))
    }

    /// The peer cap, the handshake and reliable rates, and the silence timeouts change on a
    /// running endpoint: a lower cap refuses the next join and keeps the peers already in, and a
    /// shorter timeout removes a silent peer already connected.
    #[test]
    fn endpoint_bounds_change_without_a_restart() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Off,
                max_peers: 4,
                ..Default::default()
            },
            [9; 32],
        );
        let mut now = 0;
        let (mut ann, _, _) = join_from(
            &mut server,
            &net,
            addr(2, 5000),
            ConditionerConfig::default(),
            &mut now,
        );
        let (mut bob, bob_peer, _) = join_from(
            &mut server,
            &net,
            addr(3, 5000),
            ConditionerConfig::default(),
            &mut now,
        );

        server.set_max_peers(2);
        assert_eq!(server.config().max_peers, 2);
        assert_eq!(server.session().max_peers(), 2);
        let mut cat = NetClient::<Mini, _>::connect(
            net.bind(addr(4, 5000)).expect("bind"),
            addr(1, 7000),
            ClientConfig {
                crypto: CryptoMode::Off,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        for _ in 0..500 {
            now += 1;
            ann.update(now);
            bob.update(now);
            cat.update(now);
            server.receive(now);
            server.update(now);
            server.flush(now);
        }
        assert!(!cat.is_connected(), "a join over the lowered cap is refused");
        assert_eq!(server.session().peers().count(), 2, "the peers already in stay");

        server.set_handshake_rates(7, 3);
        assert_eq!(server.config().max_handshakes_per_s, 7);
        assert_eq!(server.config().handshakes_per_ip_per_s, 3);
        server.set_reliable_msgs_per_s(40);
        assert_eq!(server.config().reliable_msgs_per_s, 40);

        server.set_timeouts(TimeoutPolicy {
            interrupt_ms: 200,
            timeout_ms: 1_000,
            start_grace_ms: 0,
        });
        assert_eq!(server.config().health.timeouts().timeout_ms, 1_000);
        assert_eq!(server.session().policy().timeouts().timeout_ms, 1_000);
        // Ann goes silent; bob keeps talking. The new timeout removes ann well before the
        // default 20 s one would.
        for _ in 0..2_000 {
            now += 1;
            bob.update(now);
            server.receive(now);
            server.update(now);
            server.flush(now);
        }
        let left: Vec<PeerId> = server.session().peers().map(|p| p.id).collect();
        assert_eq!(
            left,
            vec![bob_peer],
            "the silent peer timed out under the new policy"
        );
    }

    #[test]
    fn essential_game_sends_refuse_failed_encodes_on_both_endpoints() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Off,
                ..Default::default()
            },
            [9; 32],
        );
        let mut now = 0;
        let (mut client, peer, _) = join_from(
            &mut server,
            &net,
            addr(2, 5000),
            ConditionerConfig::default(),
            &mut now,
        );
        let bad = Bytes(vec![0; usize::from(u16::MAX) + 1]);
        let expected = Err(SendError::Encode(WireError::TooLong {
            len: usize::from(u16::MAX) + 1,
            max: usize::from(u16::MAX),
        }));
        assert_eq!(server.send_essential_message(peer, &bad), expected);
        assert_eq!(client.send_essential_message(&bad), expected);
        assert_eq!(server.totals().encode_errors, 1);
        assert_eq!(client.totals().encode_errors, 1);
        for _ in 0..30 {
            now += 10;
            server.update(now);
            client.update(now);
        }
        assert!(client.is_connected());
        assert_eq!(server.totals().malformed, 0);
    }

    #[test]
    fn password_replacement_refreshes_salt_even_for_the_same_password() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig {
                password: Some("same".into()),
                ..Default::default()
            },
            [9; 32],
        );
        let old = server.gate.clone();
        let nonce = [3; 16];
        let old_proof = crate::password::prove("same", &old.salt(), &nonce);
        server.set_password(Some("same".into()));
        assert_ne!(old.salt(), server.gate.salt());
        assert!(!server.gate.accepts(&nonce, &old_proof));
        let proof = crate::password::prove("same", &server.gate.salt(), &nonce);
        assert!(server.gate.accepts(&nonce, &proof));
        server.set_password(None);
        assert!(server.gate.is_open());
        server.set_password(Some(String::new()));
        assert!(!server.gate.is_open(), "empty password remains a gate");
    }

    /// ADR-4772: a ban's stored expiry and the checks against it
    /// are functions of the injected clock, not of the system clock.
    #[test]
    fn ban_expiry_follows_the_injected_unix_clock() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig::default(),
            [9; 32],
        );
        server.set_unix_now_s(1_000);
        server.ban_ip(addr(2, 5000).ip(), "spam", 60);
        let stored = server.session().bans()[0].expires_unix_s;
        assert_eq!(stored, 1_060, "the expiry is now + seconds on the injected clock");
        assert!(
            server.session().is_banned(addr(2, 5000).ip(), 1_059),
            "still banned before the expiry"
        );
        assert!(
            !server.session().is_banned(addr(2, 5000).ip(), 1_060),
            "the expiry second lifts the ban"
        );
    }

    #[test]
    fn exact_address_ban_expiry_follows_the_injected_unix_clock() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig::default(),
            [9; 32],
        );
        server.set_unix_now_s(1_000);
        server.ban_ip_exact(addr(2, 5000).ip(), "spam", 60);
        let stored = server.session().bans()[0].expires_unix_s;
        assert_eq!(stored, 1_060, "the expiry is now + seconds on the injected clock");
        assert!(
            server.session().is_banned(addr(2, 5000).ip(), 1_059),
            "still banned before the expiry"
        );
        assert!(
            !server.session().is_banned(addr(2, 5000).ip(), 1_060),
            "the expiry second lifts the ban"
        );
    }

    /// ADR-5444: a directly driven `NetServer` with no injected clock must still honor timed
    /// bans; with a clock of 0 a timed ban would store `0 + seconds` (an expiry in 1970), stay
    /// active for the server's whole life, and expire at once the moment the host injected the
    /// real clock. The server carries the wall second at
    /// construction and derives the unix clock from the monotonic progression until an explicit
    /// injection.
    #[test]
    fn a_timed_ban_expires_on_the_derived_unix_clock() {
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig::default(),
            [9; 32],
        );
        let base = server.now_unix_s();
        assert!(
            base > 1_000_000_000,
            "the derived clock starts at the wall base, not 1970: {base}"
        );
        let ip = addr(2, 5000).ip();
        server.ban_ip(ip, "spam", 60);
        let stored = server.session().bans()[0].expires_unix_s;
        assert!(
            (base + 60..=base + 62).contains(&stored),
            "the expiry is the wall base + 60: stored {stored}, base {base}"
        );
        // Drive 61 seconds of the monotonic clock without any injection.
        for sec in 0..=61u64 {
            server.update(sec * 1000);
        }
        assert!(
            !server.session().is_banned(ip, server.now_unix_s()),
            "the ban lifted after 61 s on the derived clock"
        );
    }

    struct Rig {
        net: LoopbackNet,
        server: NetServer<Mini, LoopbackSocket>,
        _client: NetClient<Mini, LoopbackSocket>,
        peer: PeerId,
        token: u32,
        client_addr: SocketAddr,
    }

    /// A joined client on a plain link; tests forge plain packets from its address.
    fn rig(mut config: ServerConfig) -> Rig {
        config.crypto = CryptoMode::Off;
        let net = LoopbackNet::new();
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(addr(1, 7000)).expect("bind"), config, [9; 32]);
        let client_addr = addr(2, 5000);
        let mut client = NetClient::<Mini, _>::connect(
            net.bind(client_addr).expect("bind"),
            addr(1, 7000),
            ClientConfig {
                crypto: CryptoMode::Off,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        for now in 0..10 {
            client.update(now);
            server.receive(now);
            server.flush(now);
        }
        let (&peer, pc) = server.conns.iter().next().expect("joined");
        let token = pc.token;
        Rig {
            net,
            server,
            _client: client,
            peer,
            token,
            client_addr,
        }
    }

    #[test]
    fn stationary_syncs_arm_early_recovery() {
        let mut r = rig(ServerConfig {
            tick_rate_hz: 60,
            tick_sync_interval_ms: 250,
            ..ServerConfig::default()
        });
        for now in [1000, 1250, 1500] {
            r.server.flush(now);
        }
        for _ in 0..3 {
            r.server.advance_tick(|_, _| {});
        }
        r.server.flush(1550);
        assert_eq!(r.server.conns[&r.peer].last_sync_ms, Some(1550));
    }

    // `send_essential_message` is the ECS bridge's (ADR-8032), so this test needs `ecs`.
    #[cfg(feature = "ecs")]
    #[test]
    fn tick_sync_timestamp_waits_for_packet_admission() {
        let mut r = rig(ServerConfig {
            tick_sync_interval_ms: 1,
            ..ServerConfig::default()
        });
        let pc = r.server.conns.get_mut(&r.peer).expect("peer");
        pc.conn = Connection::new(LinkConfig {
            max_packets_per_poll: 1,
            ..LinkConfig::default()
        });
        pc.last_sync_ms = None;
        for now in 10..42 {
            r.server.flush(now);
        }
        let sent_at = r.server.conns[&r.peer].last_sync_ms;
        assert_eq!(sent_at, Some(41));
        // Fill the actual one-packet budget with earlier essential traffic. An outstanding
        // ACK horizon is no longer an admission barrier (ADR-7988).
        let pc = &r.server.conns[&r.peer];
        let max = pc.conn.max_unreliable_bytes(pc.header_bytes());
        r.server
            .send_essential_message(r.peer, &Bytes(vec![0; max - 3]))
            .expect("one full packet ahead of sync");
        r.server.flush(42);
        assert_eq!(
            r.server.conns[&r.peer].last_sync_ms, sent_at,
            "a queued sync must not advance last_sync_ms when the packet budget is full"
        );
        r._client.update(43);
        r.server.receive(43);
        r.server.flush(43);
        assert_eq!(
            r.server.conns[&r.peer].last_sync_ms,
            Some(43),
            "the next poll admits the queued sync"
        );
    }

    impl Rig {
        /// Delivers `body` to the server as a payload from the client's address.
        fn forge(&mut self, seq: u16, records: &[u8], now: u64) {
            let mut w = WireWriter::new();
            w.raw(&connected_header(PacketKind::Payload, self.token));
            // Wire 5: flags (a 2-byte packet number, no acknowledgment frame), then a number past
            // the client's own handshake traffic.
            w.u8(0x01);
            w.u16(seq + 500);
            w.raw(records);
            let bytes = w.finish();
            self.server.handle_datagram(&bytes, self.client_addr);
            self.server.now_ms = now;
        }

        fn begin_receive(&mut self) {
            for pc in self.server.conns.values_mut() {
                pc.unreliable = 0;
                pc.reliable = 0;
                pc.accept_resent = false;
            }
        }
    }

    fn events(s: &mut NetServer<Mini, LoopbackSocket>) -> Vec<ServerEvent<Mini>> {
        std::iter::from_fn(|| s.poll_event()).collect()
    }

    fn left_with(evs: &[ServerEvent<Mini>], reason: DisconnectReason) -> bool {
        evs.iter()
            .any(|e| matches!(e, ServerEvent::PeerLeft { reason: r, .. } if *r == reason))
    }

    /// `n` empty game messages as unreliable records: lane byte + a zero-length payload.
    fn unreliable_records(n: usize) -> Vec<u8> {
        let mut w = WireWriter::new();
        for _ in 0..n {
            w.u8(0x01);
            w.u16(3);
            w.u8(LANE_GAME);
            w.u16(0);
        }
        w.finish()
    }

    fn reliable_records(first_id: u16, n: u16) -> Vec<u8> {
        let mut w = WireWriter::new();
        for i in 0..n {
            w.u8(0x02);
            w.u16(first_id.wrapping_add(i));
            w.u16(3);
            w.u8(LANE_GAME);
            w.u16(0);
        }
        w.finish()
    }

    /// One peer delivers a bounded number of messages per receive. Unreliable
    /// excess is dropped and the peer stays.
    #[test]
    fn unreliable_excess_is_dropped_per_receive() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let packets = MAX_PEER_MESSAGES_PER_RECEIVE as usize / 128 + 2;
        r.begin_receive();
        for i in 0..packets {
            r.forge(i as u16 + 1, &unreliable_records(128), 20);
        }
        let got = events(&mut r.server);
        assert_eq!(got.len(), MAX_PEER_MESSAGES_PER_RECEIVE as usize);
        assert_eq!(
            r.server.totals().inbound_dropped as usize,
            packets * 128 - MAX_PEER_MESSAGES_PER_RECEIVE as usize
        );
        assert!(r.server.conns.contains_key(&r.peer));
        // The next receive starts a fresh budget.
        r.begin_receive();
        r.forge(packets as u16 + 1, &unreliable_records(1), 21);
        assert_eq!(events(&mut r.server).len(), 1);
    }

    /// A reliable message past the cap cannot be dropped: the peer goes with `Flood`.
    #[test]
    fn reliable_excess_disconnects_with_flood() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        r.begin_receive();
        let mut id = 0u16;
        for i in 0..=(MAX_PEER_MESSAGES_PER_RECEIVE as u16 / 128) {
            r.forge(i + 1, &reliable_records(id, 128), 20);
            id = id.wrapping_add(128);
        }
        assert!(!r.server.conns.contains_key(&r.peer));
        assert!(left_with(&events(&mut r.server), DisconnectReason::Flood));
    }

    /// Garbage from a connected peer ends it even if a keepalive slips through
    /// now and then. A rare bad packet does not.
    #[test]
    fn sustained_garbage_removes_the_peer() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let bad_tag = [0x7Fu8, 0, 0];
        let mut seq = 0u16;
        // One packet a millisecond (1,000 a second, inside the inbound packet rate, ADR-8181).
        let mut now = 20;
        for _ in 0..12 {
            for _ in 0..100 {
                now += 1;
                r.forge(seq, &bad_tag, now);
            }
            seq += 1;
            now += 1;
            r.forge(seq, &[], now);
            seq += 1;
        }
        assert!(
            !r.server.conns.contains_key(&r.peer),
            "the keepalives bought nothing"
        );
        assert!(left_with(
            &events(&mut r.server),
            DisconnectReason::MalformedPacket
        ));

        // ADR-8181 replaced the credit with a leak in time: good traffic no longer pays bad traffic
        // off, so bad/good alternation is removed too (it used to stay forever).
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let mut now = 20;
        for i in 0..5000u16 {
            now += 1;
            r.forge(i * 2, &bad_tag, now);
            r.forge(i * 2 + 1, &[], now);
        }
        assert!(
            !r.server.conns.contains_key(&r.peer),
            "good traffic no longer pays bad traffic off"
        );
        assert!(left_with(
            &events(&mut r.server),
            DisconnectReason::MalformedPacket
        ));
    }

    /// A datagram with a wrong token never charges the peer whose address it claims.
    #[test]
    fn forged_packets_do_not_charge_the_victim() {
        let mut r = rig(ServerConfig::default());
        r.token = r.token.wrapping_add(1);
        for i in 0..(MALFORMED_SCORE_LIMIT as u16 + 8) {
            r.forge(i, &[0x7F, 0, 0], 20);
        }
        assert!(r.server.conns.contains_key(&r.peer));
    }

    /// ADR-3283, ADR-4936: a `ConnectRequest` is not charged to its unproved source, so a flood of them is
    /// answered one for one (each answer is no larger than its request) and spends no per-source
    /// budget; only the pre-proof answer budget (`pre_proof_answers_per_s`: per-prefix fair shares
    /// under a server-wide cap since ADR-8718; a prefix asking alone has all of it) bounds the
    /// answers, and the per-address budget binds the packets that bring a cookie back
    /// (`net_hardening_wave2::a_proved_source_is_still_held_to_its_handshake_budget`). A pre-join
    /// source can be banned: its `ConnectRequest` is still answered with a `Challenge` (the
    /// address is unproved, and the ban check was moved behind the cookie so the padded request
    /// no longer scans the ban list), and the ban refuses the join once the address proves
    /// itself, in `on_key_init` and the join admission
    /// (`loopback::kick_and_ban_reach_the_client_and_ban_blocks_rejoin`).
    #[test]
    fn connect_requests_spend_no_budget_and_a_pre_join_source_can_be_banned() {
        let mut r = rig(ServerConfig {
            handshakes_per_ip_per_s: 4,
            ..ServerConfig::default()
        });
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        let flood = addr(4, 1000);
        let mut answered = 0;
        let mut socket = r.net.bind(flood).expect("bind");
        for _ in 0..40 {
            r.server.handle_datagram(&request, flood);
            let mut buf = [0u8; 256];
            if socket.recv_from(&mut buf).expect("io").is_some() {
                answered += 1;
            }
        }
        assert_eq!(answered, 40, "a reply no larger than its request, never a budget");
        assert_eq!(r.server.handshakes_refused(), 0);
        let other = addr(5, 1000);
        let mut socket = r.net.bind(other).expect("bind");
        r.server.handle_datagram(&request, other);
        let mut buf = [0u8; 256];
        assert!(socket.recv_from(&mut buf).expect("io").is_some());
        r.server.ban_ip(other.ip(), "scanner", 0);
        r.server.now_ms += 10_000;
        r.server.handle_datagram(&request, other);
        let (n, _) = socket.recv_from(&mut buf).expect("io").expect("answer");
        // The ban check moved behind the cookie (ADR-4936): an unproved source still gets its
        // `Challenge`, and is refused once the address proves itself (in `on_key_init` / the join
        // admission), never at the ban-list scan this padded request used to cost.
        assert!(crate::handshake::split_datagram(&buf[..n]).is_some_and(|(k, _)| k == PacketKind::Challenge));
        assert!(
            r.server
                .session
                .is_banned(other.ip(), crate::session::unix_now_s())
        );
    }

    /// Copies of a `KeyInit` whose reply was lost draw on the same budget as every answer before the
    /// join, so repeating one cannot make the server send without limit.
    #[test]
    fn copies_of_a_key_init_are_answered_within_the_budget() {
        let net = LoopbackNet::new();
        let (server_addr, client_addr) = (addr(1, 7100), addr(2, 5100));
        let config = ServerConfig {
            pre_proof_answers_per_s: 4,
            ..ServerConfig::default()
        };
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(server_addr).expect("bind"), config, [9; 32]);
        let mut client = NetClient::<Mini, _>::connect(
            net.bind(client_addr).expect("bind"),
            server_addr,
            ClientConfig::default(),
            &(),
        )
        .expect("join fits");
        client.update(0);
        server.receive(0);
        server.flush(0);
        client.update(1);
        let mut buf = [0u8; 2048];
        let (n, from) = server.socket.recv_from(&mut buf).expect("io").expect("KeyInit");
        assert_eq!(from, client_addr);
        server.now_ms = 1_500;
        server.handle_datagram(&buf[..n], from);
        assert_eq!(server.totals().handshakes, 1, "the key exchange ran");
        let before = server.totals();
        for _ in 0..20 {
            server.handle_datagram(&buf[..n], from);
        }
        let after = server.totals();
        assert_eq!(after.handshakes, 1, "no more curve work");
        let answered = after.datagrams_out - before.datagrams_out;
        assert!((1..=4).contains(&answered), "{answered} replies");
        assert_eq!(after.pre_proof_shed - before.pre_proof_shed, 20 - answered);
    }

    /// ADR-4936: the answers a `ConnectRequest` can draw on are capped
    /// server-globally, so a spoofed-address flood cannot turn the server into a 1:1 reflector;
    /// over the cap a request is dropped without an answer. (All twenty sources here are one /24,
    /// which asks alone, so its fair share is the whole cap, ADR-8718.)
    #[test]
    fn pre_proof_answers_are_globally_shed() {
        let mut r = rig(ServerConfig {
            pre_proof_answers_per_s: 5,
            ..ServerConfig::default()
        });
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        // Every request names a different unproved address: no per-address cap can exist for them
        // (a forger would spend the victim's allowance), so only the global shed answers. A fresh
        // second, so the rig's own join handshake is not charged to this window.
        r.server.now_ms += 1_000;
        let mut answered = 0;
        for i in 0..20_u16 {
            let from = addr((20 + i) as u8, 1000);
            let mut socket = r.net.bind(from).expect("bind");
            r.server.handle_datagram(&request, from);
            let mut buf = [0u8; 256];
            if socket.recv_from(&mut buf).expect("io").is_some() {
                answered += 1;
            }
        }
        assert_eq!(answered, 5, "the cap, then silence");
        assert_eq!(r.server.totals().pre_proof_shed, 15);

        // The next second answers again, and `0` disables the shed entirely.
        r.server.now_ms += 1_000;
        let mut socket = r.net.bind(addr(50, 1000)).expect("bind");
        r.server.handle_datagram(&request, addr(50, 1000));
        let mut buf = [0u8; 256];
        assert!(socket.recv_from(&mut buf).expect("io").is_some(), "a new second");

        let mut open = rig(ServerConfig {
            pre_proof_answers_per_s: 0,
            ..ServerConfig::default()
        });
        let mut answered = 0;
        for i in 0..20_u16 {
            let from = addr((60 + i) as u8, 1000);
            let mut socket = open.net.bind(from).expect("bind");
            open.server.handle_datagram(&request, from);
            let mut buf = [0u8; 256];
            if socket.recv_from(&mut buf).expect("io").is_some() {
                answered += 1;
            }
        }
        assert_eq!(answered, 20, "0 = no limit");
    }

    /// Spec 120 § 11.4 (N218, ADR-8718; the soak's `forged-handshake` wedge): forged requests from
    /// 200 /24s, 20,000 a second (about five times the default cap), spend those prefixes' fair
    /// shares (about 19 answers a second each), and a real client in another /24 asking every
    /// 250 ms is answered every time. Before, one first-come server-wide cap was spent in the
    /// first fifth of every second, and the real client's requests after that went unanswered.
    #[test]
    fn a_forged_flood_from_many_prefixes_leaves_a_real_prefix_its_answers() {
        let mut r = rig(ServerConfig::default());
        assert_eq!(
            r.server.config.pre_proof_answers_per_s, 4_096,
            "spec 120 § 11.4's default"
        );
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        let real = SocketAddr::from(([10, 9, 0, 5], 1000));
        let mut socket = r.net.bind(real).expect("bind");
        let start = r.server.now_ms + 1_000;
        let (mut asked, mut answered) = (0, 0);
        for step in 0..300_u64 {
            // One server read per 10 ms step, as a host polls: each read has its own
            // unattributed-datagram allowance (`MAX_DATAGRAMS_PER_RECEIVE`).
            r.server.receive(start + step * 10);
            for k in 0..200_u64 {
                let p = (step * 200 + k) % 200;
                let forged = SocketAddr::from(([20, p as u8, 7, 9], 1000));
                r.server.handle_datagram(&request, forged);
            }
            // The flood's first second fills every bucket; judge the real client after it.
            if step >= 100 && step.is_multiple_of(25) {
                asked += 1;
                r.server.handle_datagram(&request, real);
                let mut buf = [0u8; 256];
                if socket.recv_from(&mut buf).expect("io").is_some() {
                    answered += 1;
                }
            }
        }
        assert_eq!(asked, 8);
        assert_eq!(answered, asked, "every real request answered under the flood");
        assert!(r.server.totals().pre_proof_shed > 40_000, "the flood was shed");
    }

    /// KI-NT-020 (ADR-10562): a flood of 20,000 datagrams waits in the socket queue ahead of a
    /// real client's `ConnectRequest`. One receive read 16,384 of them and left the client's request
    /// (and every other peer's datagrams behind the flood) for a later receive; a socket that reads
    /// in batches now reaches it in the same receive, and the flood still costs no answer.
    #[test]
    fn a_flood_past_the_single_read_cap_does_not_hold_a_real_client_back() {
        let mut r = rig(ServerConfig::default());
        let server_addr = addr(1, 7000);
        let mut flooder = r.net.bind(SocketAddr::from(([30, 1, 2, 3], 999))).expect("bind");
        // Garbage of an unknown packet kind: dropped after one byte, as a flood is.
        for _ in 0..20_000 {
            flooder.send_to(&[0xEE; 48], server_addr).expect("send");
        }
        let real = SocketAddr::from(([10, 9, 0, 5], 1000));
        let mut socket = r.net.bind(real).expect("bind");
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        socket.send_to(&request, server_addr).expect("send");
        let before = r.server.totals().datagrams_in;
        let now = r.server.now_ms + 1;
        r.server.receive(now);
        assert!(
            r.server.totals().datagrams_in - before >= 20_001,
            "the whole queue was read in one receive"
        );
        assert!(
            !drain_kinds(&mut socket).is_empty(),
            "the real client was answered in the same receive"
        );
        let mut buf = [0u8; 64];
        assert!(
            flooder.recv_from(&mut buf).expect("io").is_none(),
            "the flood got nothing back"
        );
    }

    /// SP-48 (ADR-10562): the receive's work budget for datagrams no connected peer owns
    /// (`MAX_DATAGRAMS_PER_RECEIVE`) was first come, first served: 5,000 `ConnectRequest`s from one
    /// /24 ahead of a real client from another prefix spent it, and the real client's request was
    /// dropped unread. One prefix now takes at most a quarter of it.
    #[test]
    fn one_prefix_cannot_spend_the_whole_unattributed_budget_of_a_receive() {
        let mut r = rig(ServerConfig::default());
        let server_addr = addr(1, 7000);
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        let mut flooders: Vec<LoopbackSocket> = (0..250u8)
            .map(|host| {
                r.net
                    .bind(SocketAddr::from(([30, 1, 2, host], 999)))
                    .expect("bind")
            })
            .collect();
        for i in 0..5_000usize {
            let n = flooders.len();
            flooders[i % n].send_to(&request, server_addr).expect("send");
        }
        let real = SocketAddr::from(([10, 9, 0, 5], 1000));
        let mut socket = r.net.bind(real).expect("bind");
        socket.send_to(&request, server_addr).expect("send");
        let now = r.server.now_ms + 1;
        r.server.receive(now);
        assert!(
            !drain_kinds(&mut socket).is_empty(),
            "the real client's request got real work"
        );
        assert!(
            r.server.totals().over_rate >= 5_000 - u64::from(MAX_UNATTRIBUTED_PER_PREFIX),
            "the flood's prefix was held to its part: {}",
            r.server.totals().over_rate
        );
    }

    fn drain_kinds(socket: &mut LoopbackSocket) -> Vec<PacketKind> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2048];
        while let Some((n, _)) = socket.recv_from(&mut buf).expect("loopback recv") {
            if let Some((kind, _)) = split_datagram(&buf[..n]) {
                out.push(kind);
            }
        }
        out
    }

    fn drain_parsed(socket: &mut LoopbackSocket) -> Vec<(PacketKind, Vec<u8>)> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2048];
        while let Some((n, _)) = socket.recv_from(&mut buf).expect("loopback recv") {
            if let Some((kind, body)) = split_datagram(&buf[..n]) {
                let cookie = (kind == PacketKind::Challenge)
                    .then(|| Challenge::decode(body).ok().map(|c| c.cookie))
                    .flatten();
                out.push((kind, cookie.unwrap_or_default().to_vec()));
            }
        }
        out
    }

    /// `CookieMinter::verify` accepts the same cookie for the
    /// whole time bucket. `on_key_init` refunds on every verify, before `key_exchanges` admits
    /// the packet, so replaying one cookie refills the prefix and the server-wide count.
    #[test]
    fn a_replayed_key_init_does_not_refill_the_pre_proof_cap() {
        let net = LoopbackNet::new();
        let cap: usize = 4;
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7000)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Required,
                pre_proof_answers_per_s: cap as u32,
                handshakes_per_ip_per_s: 1,
                ..ServerConfig::default()
            },
            [9; 32],
        );
        server.now_ms = 20_000;
        let from = addr(4, 1000);
        let mut socket = net.bind(from).expect("bind");
        let request = ConnectRequest {
            protocol_id: protocol_id::<Mini>(),
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: true,
        }
        .to_datagram();
        let cookie = {
            let mut found = None;
            let mut challenges: usize = 0;
            for _ in 0..cap {
                server.handle_datagram(&request, from);
                for (kind, body) in drain_parsed(&mut socket) {
                    if kind == PacketKind::Challenge {
                        challenges += 1;
                        if found.is_none() && body.len() == 16 {
                            let mut c = [0u8; 16];
                            c.copy_from_slice(&body);
                            found = Some(c);
                        }
                    }
                }
            }
            assert_eq!(challenges, cap);
            found.expect("cookie")
        };
        let init = KeyInit {
            client_nonce: 7,
            cookie,
            version: CRYPTO_VERSION,
            noise: [0; 32],
        }
        .to_datagram();
        for _ in 0..cap {
            server.handle_datagram(&init, from);
            let _ = drain_kinds(&mut socket);
        }
        let mut second_wave = 0;
        for _ in 0..cap {
            server.handle_datagram(&request, from);
            second_wave += drain_kinds(&mut socket)
                .into_iter()
                .filter(|k| *k == PacketKind::Challenge)
                .count();
        }
        assert!(
            second_wave <= 1,
            "one cookie replayed {cap} times funded {second_wave} more challenges after the cap of {cap} was spent"
        );
    }

    /// A cookie names an address, not a port, so one address can send proved `KeyInit`s from any
    /// number of ports. It may have one second of its own handshake limit waiting, and the next
    /// joiner still gets a place; a relay's address, which many clients share, is not limited.
    #[test]
    fn one_address_cannot_fill_the_deferred_key_init_queue() {
        for relayed in [false, true] {
            let net = LoopbackNet::new();
            let mut server: NetServer<Mini, _> = NetServer::with_secret(
                net.bind(addr(1, 7000)).expect("bind"),
                ServerConfig {
                    crypto: CryptoMode::Required,
                    ..ServerConfig::default()
                },
                [9; 32],
            );
            server.now_ms = 20_000;
            let share = server.config.handshakes_per_ip_per_s as usize;
            if relayed {
                server.add_relay_ip(addr(4, 0).ip());
            }
            let key_init = |server: &NetServer<Mini, _>, from: SocketAddr| {
                KeyInit {
                    client_nonce: 7,
                    cookie: server.minter.cookie(from, 7, server.now_ms),
                    version: CRYPTO_VERSION,
                    noise: [0; 32],
                }
                .to_datagram()
            };
            for i in 0..(MAX_KEY_EXCHANGES_PER_RECEIVE + 2 * MAX_DEFERRED_KEY_INITS) as u16 {
                let from = addr(4, 1_000 + i);
                let init = key_init(&server, from);
                server.handle_datagram(&init, from);
            }
            assert_eq!(server.key_exchanges_this_receive, MAX_KEY_EXCHANGES_PER_RECEIVE);
            let waiting = if relayed { MAX_DEFERRED_KEY_INITS } else { share };
            assert_eq!(server.deferred_key_inits.len(), waiting, "relayed: {relayed}");
            assert_eq!(
                server.totals.handshakes_refused,
                (2 * MAX_DEFERRED_KEY_INITS - waiting) as u64
            );
            if relayed {
                continue;
            }
            let joiner = addr(5, 1_000);
            let init = key_init(&server, joiner);
            server.handle_datagram(&init, joiner);
            assert_eq!(server.deferred_key_inits.back().map(|(_, f)| *f), Some(joiner));
            // Every entry is handled within one pass per budget of entries.
            for pass in 1..=(share + 1).div_ceil(MAX_KEY_EXCHANGES_PER_RECEIVE) as u64 {
                server.receive(20_000 + 33 * pass);
            }
            assert!(server.deferred_key_inits.is_empty());
        }
    }

    /// On an encrypting server a valid `ChallengeResponse` is refunded and then refused
    /// with a plaintext `Deny` that never passes `try_admit`. Replays of one cookie are one
    /// `Deny` each, and they reopen the cap for another wave of challenges.
    #[test]
    fn a_replayed_challenge_response_is_not_an_uncapped_deny() {
        let net = LoopbackNet::new();
        let cap: usize = 4;
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7100)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Required,
                pre_proof_answers_per_s: cap as u32,
                ..ServerConfig::default()
            },
            [9; 32],
        );
        server.now_ms = 20_000;
        let from = addr(6, 1000);
        let mut socket = net.bind(from).expect("bind");
        let request = ConnectRequest {
            protocol_id: protocol_id::<Mini>(),
            client_nonce: 11,
            crypto_version: CRYPTO_VERSION,
            crypto_required: true,
        }
        .to_datagram();
        let mut cookie = [0u8; 16];
        let mut challenges: usize = 0;
        for _ in 0..cap {
            server.handle_datagram(&request, from);
            for (kind, body) in drain_parsed(&mut socket) {
                if kind == PacketKind::Challenge {
                    challenges += 1;
                    if body.len() == 16 {
                        cookie.copy_from_slice(&body);
                    }
                }
            }
        }
        assert_eq!(challenges, cap);
        let response = ChallengeResponse {
            client_nonce: 11,
            cookie,
            token: JoinToken {
                name: "a".to_owned(),
                role: PeerRole::Player,
                build: String::new(),
                password_proof: [0; 32],
                join_data: Vec::new(),
                resume: None,
            },
        }
        .to_datagram()
        .expect("token fits");
        let mut denies = 0;
        for _ in 0..cap {
            server.handle_datagram(&response, from);
            denies += drain_kinds(&mut socket)
                .into_iter()
                .filter(|k| *k == PacketKind::Deny)
                .count();
        }
        let mut second_wave = 0;
        for _ in 0..cap {
            server.handle_datagram(&request, from);
            second_wave += drain_kinds(&mut socket)
                .into_iter()
                .filter(|k| *k == PacketKind::Challenge)
                .count();
        }
        assert!(
            denies <= 1,
            "one cookie replayed {cap} times produced {denies} Denies, none of them admitted"
        );
        assert!(
            second_wave <= 1,
            "those refunds funded {second_wave} more challenges in the same second"
        );
    }

    /// ADR-8764: a proof gives back a slot of the count of the second its answer was sent in,
    /// never of a later one. A source that reads its own `Challenge`s in one second, then spends
    /// the next second's cap on requests forged from its neighbours' addresses, cannot use its
    /// still-valid cookies to reopen that cap for more answers to the neighbours.
    #[test]
    fn last_seconds_cookies_do_not_reopen_this_seconds_cap() {
        let net = LoopbackNet::new();
        let cap: usize = 4;
        let mut server: NetServer<Mini, _> = NetServer::with_secret(
            net.bind(addr(1, 7200)).expect("bind"),
            ServerConfig {
                crypto: CryptoMode::Required,
                pre_proof_answers_per_s: cap as u32,
                ..ServerConfig::default()
            },
            [9; 32],
        );
        let request = |nonce: u64| {
            ConnectRequest {
                protocol_id: protocol_id::<Mini>(),
                client_nonce: nonce,
                crypto_version: CRYPTO_VERSION,
                crypto_required: true,
            }
            .to_datagram()
        };
        // Second 20: the reader collects two cookies of its own.
        server.now_ms = 20_000;
        let reader = addr(4, 1000);
        let mut reader_socket = net.bind(reader).expect("bind");
        let mut cookies = Vec::new();
        for nonce in [1, 2] {
            server.handle_datagram(&request(nonce), reader);
            for (kind, body) in drain_parsed(&mut reader_socket) {
                if kind == PacketKind::Challenge && body.len() == 16 {
                    let mut c = [0u8; 16];
                    c.copy_from_slice(&body);
                    cookies.push((nonce, c));
                }
            }
        }
        assert_eq!(cookies.len(), 2);
        // Second 21: requests forged from neighbours in the same /24 spend the cap.
        server.now_ms = 21_000;
        let mut neighbours: Vec<_> = (0..2 * cap as u16)
            .map(|k| {
                let a = addr(5, 2000 + k);
                (a, net.bind(a).expect("bind"))
            })
            .collect();
        let mut answered = 0;
        for (k, (a, socket)) in neighbours.iter_mut().take(cap).enumerate() {
            server.handle_datagram(&request(100 + k as u64), *a);
            answered += drain_kinds(socket).len();
        }
        assert_eq!(answered, cap, "the forged requests spent this second's cap");
        // Both cookies are valid (one cookie bucket) and prove last second's answers.
        for (nonce, cookie) in &cookies {
            let init = KeyInit {
                client_nonce: *nonce,
                cookie: *cookie,
                version: CRYPTO_VERSION,
                noise: [0; 32],
            }
            .to_datagram();
            server.handle_datagram(&init, reader);
            let _ = drain_kinds(&mut reader_socket);
        }
        let mut more = 0;
        for (k, (a, socket)) in neighbours.iter_mut().skip(cap).enumerate() {
            server.handle_datagram(&request(200 + k as u64), *a);
            more += drain_kinds(socket).len();
        }
        assert_eq!(
            more, 0,
            "last second's proofs reopened this second's cap for {more} more forged answers"
        );
    }

    /// A burst of unreliable traffic does not count against the reliable stream.
    #[test]
    fn the_channels_have_separate_budgets() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let packets = MAX_PEER_MESSAGES_PER_RECEIVE as usize / 128 + 2;
        r.begin_receive();
        for i in 0..packets {
            r.forge(i as u16 + 1, &unreliable_records(128), 20);
        }
        r.forge(packets as u16 + 1, &reliable_records(0, 4), 20);
        assert!(r.server.conns.contains_key(&r.peer), "still connected");
        let got = events(&mut r.server);
        assert_eq!(got.len(), MAX_PEER_MESSAGES_PER_RECEIVE as usize + 4);
    }

    /// Forged `ConnectRequest`s in a victim's name cannot use up its joins.
    #[test]
    fn forged_requests_do_not_spend_a_real_clients_joins() {
        let net = LoopbackNet::new();
        let config = ServerConfig {
            handshakes_per_ip_per_s: 2,
            crypto: CryptoMode::Off,
            ..ServerConfig::default()
        };
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(addr(1, 7000)).expect("bind"), config, [9; 32]);
        let victim = addr(2, 5000);
        let mut client = NetClient::<Mini, _>::connect(
            net.bind(victim).expect("bind"),
            addr(1, 7000),
            ClientConfig {
                crypto: CryptoMode::Off,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        client.update(0);
        server.receive(0);
        server.flush(0);
        client.update(1);
        // The cookie is out. Now the bucket for this IP is spent by a spoofer.
        let request = ConnectRequest {
            protocol_id: crate::payload::protocol_id::<Mini>(),
            client_nonce: 99,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        for _ in 0..16 {
            server.handle_datagram(&request, addr(2, 6000));
        }
        server.receive(2);
        server.flush(2);
        client.update(3);
        assert!(client.is_connected(), "the join went through");
    }

    /// One IP cannot take every slot by default.
    #[test]
    fn one_ip_holds_a_limited_number_of_slots_by_default() {
        assert_eq!(ServerConfig::default().max_peers_per_ip, 8);
        assert!(ServerConfig::default().max_peers_per_ip < ServerConfig::default().max_peers);
    }

    /// A scanner learns no game id from a protocol mismatch.
    #[test]
    fn a_protocol_mismatch_names_no_game() {
        let mut r = rig(ServerConfig::default());
        let request = ConnectRequest {
            protocol_id: 1,
            client_nonce: 7,
            crypto_version: CRYPTO_VERSION,
            crypto_required: false,
        }
        .to_datagram();
        let scanner = addr(6, 1000);
        let mut socket = r.net.bind(scanner).expect("bind");
        r.server.handle_datagram(&request, scanner);
        let mut buf = [0u8; 256];
        let (n, _) = socket.recv_from(&mut buf).expect("io").expect("deny");
        let (_, body) = crate::handshake::split_datagram(&buf[..n]).expect("regia traffic");
        let deny = Deny::decode(body).expect("deny");
        assert!(!deny.detail.contains(Mini::GAME_ID), "{}", deny.detail);
    }

    /// One reliable message split into forged fragments of at most `frag` bytes, ids from
    /// `first_id`, one record per returned packet body.
    fn reliable_fragments(first_id: u16, message: &[u8], frag: usize) -> Vec<Vec<u8>> {
        let chunks: Vec<&[u8]> = message.chunks(frag).collect();
        let last = chunks.len().saturating_sub(1);
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| {
                let mut w = WireWriter::new();
                w.u8(if i < last { 0x82 } else { 0x02 });
                w.u16(first_id.wrapping_add(i as u16));
                w.u16(chunk.len() as u16);
                w.raw(chunk);
                w.finish()
            })
            .collect()
    }

    /// `LANE_INPUT_RELIABLE | tick | tail`.
    fn reliable_input(tick: u64, tail: &[u8]) -> Vec<u8> {
        let mut w = WireWriter::new();
        w.u8(LANE_INPUT_RELIABLE);
        w.u64(tick);
        w.raw(tail);
        w.finish()
    }

    /// ADR-7896: a reliable input, fragmented, lands in the tick driver on its tick.
    #[test]
    fn a_fragmented_reliable_input_lands_on_its_tick() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let message = reliable_input(2, &[42]);
        for (i, body) in reliable_fragments(0, &message, 4).iter().enumerate() {
            r.begin_receive();
            r.forge(i as u16 + 1, body, 20);
        }
        assert_eq!(r.server.totals().reliable_inputs, 1);
        assert_eq!(r.server.totals().malformed, 0);
        r.server.advance_tick(|_, _| {});
        r.server.advance_tick(|_, _| {});
        let inputs = r.server.advance_tick(|_, _| {});
        assert_eq!(inputs.get(&r.peer), Some(&42), "on tick 2");
    }

    /// ADR-7896: a reliable input longer than `MAX_RELIABLE_INPUT_BYTES` is refused after its
    /// fragments reassemble, before the input decoder runs, and counted against the peer.
    #[test]
    fn an_over_limit_reliable_input_stream_is_refused() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let message = reliable_input(0, &vec![7u8; crate::tick::MAX_RELIABLE_INPUT_BYTES + 1]);
        for (i, body) in reliable_fragments(0, &message, 1000).iter().enumerate() {
            r.begin_receive();
            r.forge(i as u16 + 1, body, 20);
        }
        assert_eq!(r.server.totals().reliable_inputs, 0, "not accepted");
        assert_eq!(r.server.totals().malformed, 1, "one hostile message");
        // Over the cap is a protocol violation (ADR-7892): the sender goes at once.
        let evs = events(&mut r.server);
        assert!(
            evs.iter().any(|e| matches!(e, ServerEvent::Rejected { peer, kind: RejectKind::InputTooLong, .. } if *peer == r.peer)),
            "{evs:?}"
        );
        assert!(left_with(&evs, DisconnectReason::ProtocolError), "{evs:?}");
        assert!(!r.server.conns.contains_key(&r.peer));
        assert!(!r.server.driver().all_ready_for(0), "no input for tick 0");
    }

    /// ADR-7896: reliable inputs that do not decode, and the reliable lane byte on the unreliable
    /// channel, are refused and counted against the peer.
    #[test]
    fn malformed_reliable_inputs_are_refused() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let truncated_tick = vec![LANE_INPUT_RELIABLE, 1, 2, 3];
        let no_input = reliable_input(0, &[]);
        let trailing = reliable_input(0, &[1, 2]);
        let mut seq = 1u16;
        for (id, message) in [truncated_tick, no_input, trailing].iter().enumerate() {
            r.begin_receive();
            r.forge(seq, &reliable_fragments(id as u16, message, 1000)[0], 20);
            seq += 1;
        }
        // On the unreliable channel the lane is refused whatever it holds.
        let valid = reliable_input(0, &[5]);
        let mut w = WireWriter::new();
        w.u8(0x01);
        w.u16(valid.len() as u16);
        w.raw(&valid);
        r.begin_receive();
        r.forge(seq, &w.finish(), 20);
        assert_eq!(r.server.totals().malformed, 4);
        assert_eq!(r.server.totals().reliable_inputs, 0);
        let kinds: Vec<RejectKind> = events(&mut r.server)
            .into_iter()
            .filter_map(|e| match e {
                ServerEvent::Rejected { kind, .. } => Some(kind),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                RejectKind::InputMalformed,
                RejectKind::InputMalformed,
                RejectKind::InputMalformed,
                RejectKind::UnknownLane
            ],
            "scored, not fatal"
        );
        assert!(r.server.conns.contains_key(&r.peer), "the peer stays");
        assert!(!r.server.driver().all_ready_for(0), "no input for tick 0");
    }

    /// A sealed join from another port of the handshake's IP moves the half-open row
    /// only after it opened under the row's keys, and the accept goes to the new port. A record
    /// with the right token and a broken tag moves nothing.
    #[test]
    fn a_pending_join_moves_to_a_new_port_only_after_it_verified() {
        let net = LoopbackNet::new();
        let server_addr = addr(1, 7000);
        let config = ServerConfig {
            crypto: CryptoMode::Required,
            ..ServerConfig::default()
        };
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(server_addr).expect("bind"), config, [9; 32]);
        let (a, b, c) = (addr(2, 5000), addr(2, 5001), addr(2, 5002));
        let mut client = NetClient::<Mini, _>::connect(
            net.bind(a).expect("bind"),
            server_addr,
            ClientConfig {
                crypto: CryptoMode::Required,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        for now in 0..10 {
            if !server.pending.is_empty() {
                break;
            }
            client.update(now);
            server.receive(now);
            server.flush(now);
        }
        assert!(server.pending.get(a).is_some(), "a half-open handshake at port A");
        // The client reads the key reply and seals its join; take it off the server's socket.
        client.update(10);
        let mut buf = [0u8; MAX_DATAGRAM_BYTES];
        let mut join = None;
        while let Some((n, from)) = server.socket.recv_from(&mut buf).expect("io") {
            if from == a && split_datagram(&buf[..n]).is_some_and(|(k, _)| k == PacketKind::Sealed) {
                join = Some(buf[..n].to_vec());
            }
        }
        let join = join.expect("the client sealed its join");
        server.now_ms = 10;
        let mut forged = join.clone();
        if let Some(tag) = forged.last_mut() {
            *tag ^= 1;
        }
        let failed = server.totals().auth_failed;
        server.handle_datagram(&forged, c);
        assert_eq!(server.totals().auth_failed, failed + 1);
        assert!(server.pending.get(a).is_some(), "a forgery moves nothing");
        assert!(server.pending.get(c).is_none());
        assert_eq!(server.session().len(), 0);
        let mut at_b = net.bind(b).expect("bind B");
        server.handle_datagram(&join, b);
        assert!(server.pending.is_empty(), "the row moved to B and joined");
        assert_eq!(server.session().peers().next().map(|p| p.addr), Some(b));
        let (n, _) = at_b
            .recv_from(&mut buf)
            .expect("io")
            .expect("the accept went to port B");
        assert_eq!(
            split_datagram(&buf[..n]).map(|(k, _)| k),
            Some(PacketKind::Sealed)
        );
    }

    /// The admitted-nonce set matches another port of the IP only, forgets a row
    /// when its cookie window closes and never holds more than its cap.
    #[test]
    fn admitted_nonces_expire_and_stay_bounded() {
        let mut set = AdmittedNonces::default();
        let (a, b) = (addr(2, 5000), addr(2, 5001));
        set.insert(a, 7, 0);
        assert!(set.admitted_elsewhere(b, 7, 1), "another port of the IP");
        assert!(
            !set.admitted_elsewhere(a, 7, 1),
            "the same address keeps its resend path"
        );
        assert!(!set.admitted_elsewhere(b, 8, 1), "another nonce");
        assert!(!set.admitted_elsewhere(addr(3, 5000), 7, 1), "another IP");
        let mapped: SocketAddr = "[::ffff:10.0.0.2]:5001".parse().expect("mapped");
        assert!(set.admitted_elsewhere(mapped, 7, 1), "canonical IP");
        let window = 2 * crate::handshake::COOKIE_BUCKET_MS;
        assert!(set.admitted_elsewhere(b, 7, window - 1));
        assert!(!set.admitted_elsewhere(b, 7, window), "the cookie window closed");
        assert!(set.rows.is_empty());
        for nonce in 0..(MAX_ADMITTED_NONCES as u64 + 10) {
            set.insert(a, nonce, window);
        }
        assert_eq!(set.rows.len(), MAX_ADMITTED_NONCES);
        assert!(
            !set.admitted_elsewhere(b, 0, window),
            "the oldest row was evicted"
        );
        assert!(set.admitted_elsewhere(b, MAX_ADMITTED_NONCES as u64 + 9, window));
    }

    /// A game whose messages carry a `u32` length, so one can be a full 256 KiB reliable message.
    #[derive(Debug, Clone, Copy)]
    struct Big;

    #[derive(Debug, Clone, PartialEq)]
    struct BigBytes(Vec<u8>);

    impl NetCodec for BigBytes {
        fn encode(&self, w: &mut WireWriter) {
            w.u32(self.0.len() as u32);
            w.raw(&self.0);
        }
        fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
            let len = r.u32()? as usize;
            Ok(Self(r.take(len)?.to_vec()))
        }
    }

    impl NetGame for Big {
        const GAME_ID: &'static str = "server-tests-big";
        const PROTOCOL_VERSION: u32 = 1;
        type JoinData = ();
        type Input = u8;
        type Message = BigBytes;
    }

    /// Joins a plain client from `from`, stepping virtual time from `*now`.
    fn join_from<G: NetGame<JoinData = ()>>(
        server: &mut NetServer<G, LoopbackSocket>,
        net: &LoopbackNet,
        from: SocketAddr,
        conditioner: ConditionerConfig,
        now: &mut u64,
    ) -> (NetClient<G, LoopbackSocket>, PeerId, u32) {
        let mut client = NetClient::<G, _>::connect(
            net.bind(from).expect("bind"),
            addr(1, 7000),
            ClientConfig {
                crypto: CryptoMode::Off,
                conditioner,
                ..ClientConfig::default()
            },
            &(),
        )
        .expect("fits");
        // Over a lossy link the handshake may need its retries.
        for _ in 0..30_000 {
            *now += 1;
            client.update(*now);
            server.receive(*now);
            server.flush(*now);
            if client.is_connected()
                && let Some(peer) = server.session.peer_by_addr(from)
            {
                let token = server.conns[&peer].token;
                return (client, peer, token);
            }
        }
        panic!("{from} did not join");
    }

    /// A plain payload of `records` from `from` under `token`, packet number `seq`.
    fn forge_from<G: NetGame>(
        server: &mut NetServer<G, LoopbackSocket>,
        token: u32,
        from: SocketAddr,
        seq: u16,
        records: &[u8],
    ) {
        let mut w = WireWriter::new();
        w.raw(&connected_header(PacketKind::Payload, token));
        // Wire 5: flags (a 2-byte packet number, no acknowledgment frame), then a number past the
        // client's own handshake traffic.
        w.u8(0x01);
        w.u16(seq.wrapping_add(500));
        w.raw(records);
        let bytes = w.finish();
        server.handle_datagram(&bytes, from);
    }

    /// A hostile peer that sends the E6 bomb: reliable fragments `1..=ids` (never the next
    /// expected id 0) once a second, and a keepalive every 100 ms.
    struct Bomber<G: NetGame> {
        from: SocketAddr,
        peer: PeerId,
        token: u32,
        seq: u16,
        ids: u16,
        _client: NetClient<G, LoopbackSocket>,
    }

    impl<G: NetGame> Bomber<G> {
        fn step(&mut self, server: &mut NetServer<G, LoopbackSocket>, now: u64, frag: usize) {
            if now.is_multiple_of(1_000) {
                for id in 1..=self.ids {
                    let mut w = WireWriter::new();
                    w.u8(0x82);
                    w.u16(id);
                    w.u16(frag as u16);
                    w.raw(&vec![0xEE; frag]);
                    self.seq = self.seq.wrapping_add(1);
                    forge_from(server, self.token, self.from, self.seq, &w.finish());
                }
            } else if now.is_multiple_of(100) {
                self.seq = self.seq.wrapping_add(1);
                forge_from(server, self.token, self.from, self.seq, &[]);
            }
        }
    }

    /// Asserts the per-peer and server-wide caps hold right now; returns the bytes all peers hold.
    fn assert_caps<G: NetGame>(server: &NetServer<G, LoopbackSocket>) -> usize {
        let mut sum = 0;
        for (peer, pc) in &server.conns {
            let held = pc.conn.reliable_buffered_bytes();
            assert!(
                held <= pc.conn.reassembly_cap_bytes(),
                "{peer} holds {held} B over its cap {}",
                pc.conn.reassembly_cap_bytes()
            );
            assert_eq!(pc.conn.stats().reliable_buffered_bytes, held);
            sum += held;
        }
        let budget = server.reassembly_budget();
        assert_eq!(budget.used(), sum, "the budget tracks every peer");
        assert!(
            budget.used() <= budget.limit(),
            "{} B over the server cap {}",
            budget.used(),
            budget.limit()
        );
        sum
    }

    /// Spec 120 § 5.2 (ADR-7981): eight peers on one IP send the E6 bomb, resent every
    /// second, with keepalives. Each holds at most its cap, all eight hold at most the server's
    /// budget, every one is dropped named (`reassembly_stalled`, or `stream_over_cap` once one
    /// stream passes its window, ADR-8302), and meanwhile an honest peer's
    /// 256 KiB reliable message over 10 % loss and reorders both ways still arrives.
    #[test]
    fn eight_bombers_on_one_ip_are_capped_and_dropped_while_a_legit_transfer_arrives() {
        let bad_link = |seed| ConditionerConfig {
            enabled: true,
            seed,
            loss: 0.10,
            duplicate: 0.01,
            reorder: 0.10,
            reorder_max_ms: 30,
            delay_ms: 8,
            jitter_ms: 30,
            ..ConditionerConfig::default()
        };
        let net = LoopbackNet::new();
        let config = ServerConfig {
            crypto: CryptoMode::Off,
            conditioner: bad_link(3),
            ..ServerConfig::default()
        };
        let mut server: NetServer<Big, _> =
            NetServer::with_secret(net.bind(addr(1, 7000)).expect("bind"), config, [9; 32]);
        let mut now = 0;
        let mut bombers: Vec<Bomber<Big>> = (0..8_u16)
            .map(|i| {
                let from = addr(2, 5000 + i);
                let (client, peer, token) =
                    join_from(&mut server, &net, from, ConditionerConfig::default(), &mut now);
                Bomber {
                    from,
                    peer,
                    token,
                    seq: 500,
                    ids: 1023,
                    _client: client,
                }
            })
            .collect();
        let legit_addr = addr(3, 5000);
        let (mut legit, legit_peer, _) = join_from(&mut server, &net, legit_addr, bad_link(4), &mut now);
        let frag = server.conns[&legit_peer].conn.max_fragment_bytes();
        let message: Vec<u8> = (0..256 * 1024 - 8_u32).map(|i| (i * 31 % 251) as u8).collect();
        legit
            .send(Channel::GAME_RPC, &BigBytes(message.clone()))
            .expect("fits");
        let start = now.next_multiple_of(1_000);
        let mut arrived = false;
        let mut stalled = Vec::new();
        let mut peak = 0;
        for now in start..start + 60_000 {
            for b in &mut bombers {
                if server.conns.contains_key(&b.peer) {
                    b.step(&mut server, now, frag);
                }
            }
            legit.update(now);
            server.receive(now);
            server.flush(now);
            peak = peak.max(assert_caps(&server));
            for e in std::iter::from_fn(|| server.poll_event()).collect::<Vec<_>>() {
                match e {
                    ServerEvent::Message {
                        peer,
                        message: BigBytes(got),
                        ..
                    } if peer == legit_peer => {
                        assert_eq!(got, message, "the message arrives whole");
                        arrived = true;
                    }
                    // A bomb of 1,023 fragments on stream 2 passes that stream's 256 KiB window
                    // (ADR-8302) unless the server budget refuses it first; then the gap stalls.
                    ServerEvent::Rejected {
                        peer,
                        kind: RejectKind::ReassemblyStalled | RejectKind::StreamOverCap,
                        ..
                    } => stalled.push(peer),
                    ServerEvent::PeerLeft { peer, reason } => {
                        assert_ne!(peer, legit_peer, "the honest peer stays ({reason:?})");
                        assert_eq!(reason, DisconnectReason::ProtocolError);
                    }
                    _ => {}
                }
            }
            if arrived && bombers.iter().all(|b| !server.conns.contains_key(&b.peer)) {
                break;
            }
        }
        stalled.sort();
        let mut expected: Vec<PeerId> = bombers.iter().map(|b| b.peer).collect();
        expected.sort();
        assert_eq!(
            stalled, expected,
            "every bomber is dropped, named reassembly_stalled or stream_over_cap"
        );
        assert!(
            arrived,
            "the honest 256 KiB message arrives (connected {}, client link {:?}, client totals {:?}, server link {:?}, budget {:?}, peak {peak})",
            legit.is_connected(),
            legit.status().link,
            legit.totals(),
            server.conns.get(&legit_peer).map(|pc| pc.conn.stats()),
            server.reassembly_budget()
        );
        assert!(server.conns.contains_key(&legit_peer));
        assert!(peak > 0, "the bombers did store something");
        assert_eq!(
            server.reassembly_budget().used(),
            server.conns[&legit_peer].conn.reliable_buffered_bytes()
        );
    }

    /// Spec 120 § 5.2: the server-wide cap holds with 64 bombers (counted bytes, no memory timing):
    /// together they never hold more than `min(64 MiB, 32 KiB x max_peers)`, the refused packets
    /// are counted, and every bomber is dropped in the end.
    #[test]
    fn the_server_wide_cap_holds_against_64_bombers() {
        let net = LoopbackNet::new();
        let config = ServerConfig {
            crypto: CryptoMode::Off,
            max_peers: 64,
            max_peers_per_ip: 0,
            ..ServerConfig::default()
        };
        assert_eq!(config.reassembly_budget_bytes(), 64 * 32 * 1024);
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(addr(1, 7000)).expect("bind"), config, [9; 32]);
        let mut now = 0;
        let mut bombers: Vec<Bomber<Mini>> = (0..64_u16)
            .map(|i| {
                let from = addr(2 + (i / 8) as u8, 5000 + i);
                let (client, peer, token) =
                    join_from(&mut server, &net, from, ConditionerConfig::default(), &mut now);
                Bomber {
                    from,
                    peer,
                    token,
                    seq: 500,
                    ids: 200,
                    _client: client,
                }
            })
            .collect();
        let frag = server.conns[&bombers[0].peer].conn.max_fragment_bytes();
        let start = now.next_multiple_of(1_000);
        let mut peak = 0;
        for now in (start..start + 120_000).step_by(100) {
            server.now_ms = now;
            for b in &mut bombers {
                if server.conns.contains_key(&b.peer) {
                    b.step(&mut server, now, frag);
                }
            }
            peak = peak.max(assert_caps(&server));
            let _ = events(&mut server);
            if server.conns.is_empty() {
                break;
            }
        }
        // 64 x 200 fragments asked for about 15 MB; the budget held about 2 MiB of it.
        assert!(
            peak > server.reassembly_budget().limit() / 2,
            "the bombers reached the cap ({peak} B)"
        );
        assert!(server.conns.is_empty(), "every bomber is dropped");
        assert_eq!(server.reassembly_budget().used(), 0, "and everything is released");
    }

    /// Spec 120 § 5.2: a peer whose fragment is longer than its link's packet carries, or whose
    /// out-of-order fragments pass its own cap, is dropped at once and named.
    #[test]
    fn an_over_long_fragment_or_an_over_cap_peer_is_dropped_named() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let frag = r.server.conns[&r.peer].conn.max_fragment_bytes();
        let mut w = WireWriter::new();
        w.u8(0x02);
        w.u16(0);
        w.u16(frag as u16 + 1);
        w.raw(&vec![1; frag + 1]);
        r.forge(1, &w.finish(), 20);
        let evs = events(&mut r.server);
        assert!(
            evs.iter().any(|e| matches!(e, ServerEvent::Rejected { peer, kind: RejectKind::FragmentTooLong, .. } if *peer == r.peer)),
            "{evs:?}"
        );
        assert!(left_with(&evs, DisconnectReason::ProtocolError), "{evs:?}");

        let mut r = rig(ServerConfig {
            link: LinkConfig {
                connection_buffer_bytes: 10_000,
                ..LinkConfig::default()
            },
            ..ServerConfig::default()
        });
        let _ = events(&mut r.server);
        assert_eq!(r.server.conns[&r.peer].conn.reassembly_cap_bytes(), 10_000);
        for id in 1..=9_u16 {
            let mut w = WireWriter::new();
            w.u8(0x82);
            w.u16(id);
            w.u16(1_000);
            w.raw(&[2; 1_000]);
            r.forge(id, &w.finish(), 20);
        }
        assert!(r.server.conns.contains_key(&r.peer), "9,000 B is within the cap");
        let mut w = WireWriter::new();
        w.u8(0x82);
        w.u16(10);
        w.u16(1_001);
        w.raw(&[2; 1_001]);
        r.forge(10, &w.finish(), 20);
        let evs = events(&mut r.server);
        assert!(
            evs.iter().any(|e| matches!(e, ServerEvent::Rejected { peer, kind: RejectKind::ReassemblyOverCap, .. } if *peer == r.peer)),
            "{evs:?}"
        );
        assert!(!r.server.conns.contains_key(&r.peer));
        assert_eq!(
            r.server.reassembly_budget().used(),
            0,
            "the dropped peer's bytes are released"
        );
    }

    /// A joined client on a sealed non-loopback link (`CryptoMode::Auto`).
    struct SealedPair {
        _net: LoopbackNet,
        server: NetServer<Mini, LoopbackSocket>,
        client: NetClient<Mini, LoopbackSocket>,
        peer: PeerId,
        client_addr: SocketAddr,
    }

    fn sealed_pair() -> SealedPair {
        sealed_pair_with(ServerConfig::default())
    }

    fn sealed_pair_with(config: ServerConfig) -> SealedPair {
        let net = LoopbackNet::new();
        let server_addr = addr(1, 7100);
        let client_addr = addr(2, 5100);
        let mut server: NetServer<Mini, _> =
            NetServer::with_secret(net.bind(server_addr).expect("bind"), config, [9; 32]);
        let mut client = NetClient::<Mini, _>::connect(
            net.bind(client_addr).expect("bind"),
            server_addr,
            ClientConfig::default(),
            &(),
        )
        .expect("join fits");
        let mut connected = false;
        for now in 0..40 {
            client.update(now);
            server.receive(now);
            server.flush(now);
            if client.is_connected() && client.is_sealed() && server.conns.len() == 1 {
                connected = true;
                break;
            }
        }
        assert!(connected, "the sealed handshake did not finish");
        let (&peer, _) = server.conns.iter().next().expect("joined");
        assert!(server.peer_sealed(peer), "Auto seals a non-loopback peer");
        let _ = events(&mut server);
        SealedPair {
            _net: net,
            server,
            client,
            peer,
            client_addr,
        }
    }

    /// Connection body: a 2-byte packet number and one record tag the connection cannot name.
    fn unknown_record(pn: u16) -> Vec<u8> {
        let mut w = WireWriter::new();
        w.u8(0x01);
        w.u16(pn);
        w.raw(&[0x7F, 0, 0]);
        w.finish()
    }

    fn deliver_at(pair: &mut SealedPair, datagram: &[u8], now: u64) {
        pair.server.now_ms = now;
        pair.server.handle_datagram(datagram, pair.client_addr);
    }

    /// ADR-8606: a sealed record whose tag verifies and whose kind byte is not a [`SealedKind`]
    /// authenticated, then failed decode. Eighty of them are 1,280 points and must remove the peer.
    /// On 358533475 `open` returns `CryptoError::Malformed` after committing the window, `note_open`
    /// drops the record, and `on_sealed` refunds it, so the score stays 0.
    #[test]
    fn authenticated_unknown_sealed_kind_scores_and_a_burst_drops_the_peer() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let before = pair.server.totals().malformed;
        for _ in 0..80 {
            let datagram = pair.client.testing_seal_kind(0x00, &[]).expect("seal");
            deliver_at(&mut pair, &datagram, now);
        }
        let opened = pair.server.totals().malformed.saturating_sub(before);
        // ADR-8666: each record up to the removal is counted; the 64th reaches 1,024 points and
        // removes the peer, and the 16 after it come from an address that holds no peer (they fail
        // the token lookup, `auth_failed`). Before the fix all 80 were counted and none scored.
        assert_eq!(
            opened,
            u64::from(MALFORMED_SCORE_LIMIT / MALFORMED_WEIGHT),
            "each record verified its tag and then failed kind decode, until the peer went"
        );
        let evs = events(&mut pair.server);
        assert!(
            left_with(&evs, DisconnectReason::MalformedPacket),
            "80 authenticated unknown-kind records are 1,280 points and must drop the peer; points {:?} events {evs:?}",
            pair.server.peer_inbound(peer).map(|s| s.malformed_points)
        );
    }

    /// ADR-8606 residual (c): an authenticated `Accept` or `Deny` is a real malformation (a client
    /// never sends one). Eighty must drop the peer. On 358533475 `on_peer_record` only increments
    /// `totals.malformed`.
    #[test]
    fn authenticated_accept_records_score_and_a_burst_drops_the_peer() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let before = pair.server.totals().malformed;
        for _ in 0..80 {
            let datagram = pair
                .client
                .testing_seal_kind(SealedKind::Accept as u8, &[])
                .expect("seal");
            deliver_at(&mut pair, &datagram, now);
        }
        let opened = pair.server.totals().malformed.saturating_sub(before);
        // As above: counted up to the removal at the 64th (ADR-8666).
        assert_eq!(
            opened,
            u64::from(MALFORMED_SCORE_LIMIT / MALFORMED_WEIGHT),
            "each Accept verified and was counted, until the peer went"
        );
        let evs = events(&mut pair.server);
        assert!(
            left_with(&evs, DisconnectReason::MalformedPacket),
            "80 authenticated Accept records are 1,280 points and must drop the peer; points {:?} events {evs:?}",
            pair.server.peer_inbound(peer).map(|s| s.malformed_points)
        );
    }

    /// v06-security-fixes-verification-c, next to ADR-8666's Accept/Deny fix: a connected peer's
    /// authenticated `Join` is answered with an `Accept` without its body being decoded. An honest
    /// client resends the same `JoinToken` (a lost accept), so a `Join` whose body is not a
    /// `JoinToken` is a real malformation the tag proves is the peer's (ADR-8606: authenticated,
    /// then failed decode). Eighty of them must score like any other and drop the peer. Fails while
    /// each one scores 0 and is answered with a fresh sealed `Accept`.
    #[test]
    fn authenticated_join_with_a_malformed_body_scores_and_a_burst_drops_the_peer() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let sealed_before = pair.server.totals().sealed_out;
        for _ in 0..80 {
            let datagram = pair
                .client
                .testing_seal_kind(SealedKind::Join as u8, &[])
                .expect("seal");
            deliver_at(&mut pair, &datagram, now);
        }
        let answered = pair.server.totals().sealed_out.saturating_sub(sealed_before);
        let evs = events(&mut pair.server);
        assert!(
            left_with(&evs, DisconnectReason::MalformedPacket),
            "80 authenticated Join records with an empty body are 1,280 points and must drop the peer; \
             points {:?}, sealed records sent back {answered}, events {evs:?}",
            pair.server.peer_inbound(peer).map(|s| s.malformed_points)
        );
    }

    /// ADR-8734: a resent `Join` whose body is a `JoinToken` (a lost accept) is still answered,
    /// scores nothing and keeps the peer, but a burst of them in one receive gets one `Accept`,
    /// and the next receive answers again. A `Join` with bytes left over after its token scores.
    #[test]
    fn a_resent_join_is_answered_once_per_receive_and_trailing_bytes_score() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let mut now = pair.server.now_ms.saturating_add(1_000);
        let token = JoinToken {
            name: "p".into(),
            role: PeerRole::Player,
            build: String::new(),
            password_proof: [0; 32],
            join_data: Vec::new(),
            resume: None,
        };
        let mut w = WireWriter::new();
        token.encode(&mut w).expect("encode");
        let body = w.finish();
        for round in 0..2u64 {
            // A fresh receive: the flag of the setup's own receives is cleared.
            now += 10;
            pair.server.receive(now);
            let sealed_before = pair.server.totals().sealed_out;
            for _ in 0..10 {
                let datagram = pair
                    .client
                    .testing_seal_kind(SealedKind::Join as u8, &body)
                    .expect("seal");
                deliver_at(&mut pair, &datagram, now);
            }
            assert_eq!(
                pair.server.totals().sealed_out.saturating_sub(sealed_before),
                1,
                "round {round}: ten resent Joins in one receive get one Accept"
            );
        }
        assert_eq!(
            pair.server.peer_inbound(peer).map(|s| s.malformed_points),
            Some(0),
            "a decodable resend is not a malformation"
        );
        assert!(!left_with(
            &events(&mut pair.server),
            DisconnectReason::MalformedPacket
        ));

        // A fresh receive again, so a missing answer is the decode's refusal, not the flag.
        now += 10;
        pair.server.receive(now);
        let mut trailing = body.clone();
        trailing.push(0);
        let datagram = pair
            .client
            .testing_seal_kind(SealedKind::Join as u8, &trailing)
            .expect("seal");
        let sealed_before = pair.server.totals().sealed_out;
        deliver_at(&mut pair, &datagram, now);
        assert_eq!(
            pair.server.peer_inbound(peer).map(|s| s.malformed_points),
            Some(u64::from(MALFORMED_WEIGHT)),
            "a token with a trailing byte scores"
        );
        assert_eq!(
            pair.server.totals().sealed_out,
            sealed_before,
            "and is not answered"
        );
    }

    /// Spec 120 § 5.2: an authenticated payload the connection cannot parse is still the peer's
    /// traffic. A gap, then one such payload every 10 s, must not keep the peer and its buffered
    /// fragments once that traffic has stood for the 4 s ceiling (each gap counts at most one
    /// minimum RTO, so forty payloads). The malformed score leaks this drip (one weight every
    /// 10 s; the bar is one every 4 s), and `on_peer_record` refreshes `last_seen` before
    /// `deliver`, so neither the score nor the 20 s silence timeout removes the peer.
    #[test]
    fn an_unparseable_authenticated_drip_cannot_hold_a_reassembly_gap_past_the_ceiling() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let t0 = pair.server.now_ms;
        let mut gap = WireWriter::new();
        // Wire 5: flags (2-byte packet number, no ack), the number, one fragment ahead of id 0.
        gap.u8(1);
        gap.u16(10);
        gap.u8(0x82);
        gap.u16(1);
        gap.u16(300);
        gap.raw(&[1; 300]);
        let datagram = pair
            .client
            .testing_seal_kind(SealedKind::Payload as u8, &gap.finish())
            .expect("seal");
        deliver_at(&mut pair, &datagram, t0);
        let held = pair
            .server
            .conns
            .get(&peer)
            .map(|pc| pc.conn.reliable_buffered_bytes())
            .unwrap_or(0);
        assert!(held > 0, "the gap fragment is stored ({held} B)");
        // Unknown packet flags: `receive_inner` rejects them before `last_rx` and the stall clock.
        let bad = {
            let mut w = WireWriter::new();
            w.u8(0x80);
            w.finish()
        };
        // Forty gaps of 10 s. Counted at the 100 ms minimum RTO that is the stall cap before a
        // sample, that is 4 s of the peer's traffic: `max(4 x RTO, 2 s)` at the unanswered cap.
        for k in 1..=40u64 {
            let now = t0 + k * 10_000;
            let datagram = pair
                .client
                .testing_seal_kind(SealedKind::Payload as u8, &bad)
                .expect("seal");
            deliver_at(&mut pair, &datagram, now);
            pair.server.receive(now);
        }
        let still = pair.server.conns.get(&peer);
        let held_after = still.map(|pc| pc.conn.reliable_buffered_bytes()).unwrap_or(0);
        let stall_ms = still.map(|pc| pc.conn.stats().reassembly_stall_ms).unwrap_or(0);
        assert!(
            still.is_none(),
            "peer {peer} still holds {held_after} B after 400 s of authenticated unparseable \
             payloads (stall {stall_ms} ms); spec 120 § 5.2"
        );
    }

    /// Spec 120 § 5.2, next to ADR-8764's payload fix: an authenticated `Join` is the peer's
    /// traffic and refreshes liveness (`on_peer_record` touches before the kind match), but it
    /// never enters `Connection::receive`, so the stall clock stays at 0. A gap, then one `Join`
    /// every 10 s, must not keep the peer and its buffered fragments once that traffic has stood
    /// for the 4 s ceiling. `Join` is not scored, so the malformed leak cannot remove the peer
    /// either, and the touch keeps the 20 s silence timeout from firing. `Accept` and `Deny` are
    /// the same match arms (they score, and one weight every 10 s leaks away).
    #[test]
    fn an_authenticated_join_drip_cannot_hold_a_reassembly_gap_past_the_ceiling() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let t0 = pair.server.now_ms;
        let mut gap = WireWriter::new();
        gap.u8(1);
        gap.u16(10);
        gap.u8(0x82);
        gap.u16(1);
        gap.u16(300);
        gap.raw(&[1; 300]);
        let datagram = pair
            .client
            .testing_seal_kind(SealedKind::Payload as u8, &gap.finish())
            .expect("seal");
        deliver_at(&mut pair, &datagram, t0);
        let held = pair
            .server
            .conns
            .get(&peer)
            .map(|pc| pc.conn.reliable_buffered_bytes())
            .unwrap_or(0);
        assert!(held > 0, "the gap fragment is stored ({held} B)");
        for k in 1..=40u64 {
            let now = t0 + k * 10_000;
            let datagram = pair
                .client
                .testing_seal_kind(SealedKind::Join as u8, &[])
                .expect("seal");
            deliver_at(&mut pair, &datagram, now);
            pair.server.receive(now);
        }
        let still = pair.server.conns.get(&peer);
        let held_after = still.map(|pc| pc.conn.reliable_buffered_bytes()).unwrap_or(0);
        let stall_ms = still.map(|pc| pc.conn.stats().reassembly_stall_ms).unwrap_or(0);
        assert!(
            still.is_none(),
            "peer {peer} still holds {held_after} B after 400 s of authenticated Join records \
             (stall {stall_ms} ms); spec 120 § 5.2"
        );
        let refused = pair.server.rejections_by_peer().peer(peer.0);
        assert_eq!(
            refused.and_then(|row| row.kinds.get("reassembly_stalled")),
            Some(&1),
            "the refusal is in net.rejections: {refused:?}"
        );
    }

    /// ADR-8606: once `slice` datagrams at the peer's address and token have failed their open,
    /// a later genuine datagram in that same receive is still opened and scored. On 358533475
    /// `admit_packet` returns `Unattributed` and `over_rate` drops it unopened, so the score stays
    /// at the control packet's 16.
    #[test]
    fn a_genuine_datagram_after_failed_opens_in_the_same_receive_is_still_scored() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let first = pair
            .client
            .testing_seal_kind(SealedKind::Payload as u8, &unknown_record(40_000))
            .expect("seal");
        deliver_at(&mut pair, &first, now);
        let control = pair.server.peer_inbound(peer).map(|s| s.malformed_points);
        assert_eq!(
            control,
            Some(u64::from(MALFORMED_WEIGHT)),
            "control: an authenticated unknown record tag scores {MALFORMED_WEIGHT}"
        );
        pair.server.peer_slice = 2;
        deliver_at(&mut pair, &first, now);
        deliver_at(&mut pair, &first, now);
        let second = pair
            .client
            .testing_seal_kind(SealedKind::Payload as u8, &unknown_record(40_001))
            .expect("seal");
        deliver_at(&mut pair, &second, now);
        let after = pair.server.peer_inbound(peer).map(|s| s.malformed_points);
        assert!(
            pair.server.conns.contains_key(&peer),
            "32 points must not remove the peer"
        );
        assert!(
            after.is_some_and(|p| p >= u64::from(MALFORMED_WEIGHT) * 2),
            "a genuine datagram after slice failed opens in the same receive must still score; points {after:?}"
        );
    }

    /// ADR-8666: an authenticated record of an unknown kind is the peer's from a rebind candidate
    /// address too (its tag is the proof, not the address): it scores 16, and the address does not
    /// become a candidate on it. Before ADR-8666 it was refused as a failed open and scored 0.
    #[test]
    fn an_authenticated_unknown_kind_from_a_new_address_scores_and_moves_nothing() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let refused = pair.server.totals().rebinds_refused;
        let datagram = pair.client.testing_seal_kind(0xFF, &[]).expect("seal");
        pair.server.now_ms = now;
        pair.server.handle_datagram(&datagram, addr(2, 5200));
        assert_eq!(
            pair.server.peer_inbound(peer).map(|s| s.malformed_points),
            Some(u64::from(MALFORMED_WEIGHT))
        );
        assert_eq!(pair.server.totals().rebinds_refused, refused + 1);
        assert_eq!(
            pair.server.session.peer(peer).map(|p| p.addr),
            Some(pair.client_addr),
            "the peer stays on its validated address"
        );
    }

    /// ADR-8734 (the verification-c nit): the stale branch of a rebind, a never-seen record older
    /// than the peer's newest from a new address, scores an authenticated unknown kind and counts
    /// a refused rebind, as the fresh branch does.
    #[test]
    fn a_stale_unknown_kind_from_a_new_address_scores_and_counts_a_refused_rebind() {
        let mut pair = sealed_pair();
        let peer = pair.peer;
        let now = pair.server.now_ms.saturating_add(1_000);
        let old = pair.client.testing_seal_kind(0xFF, &[]).expect("seal");
        let newer = pair
            .client
            .testing_seal_kind(SealedKind::Payload as u8, &[])
            .expect("seal");
        deliver_at(&mut pair, &newer, now);
        let points = pair.server.peer_inbound(peer).map(|s| s.malformed_points);
        let refused = pair.server.totals().rebinds_refused;
        pair.server.handle_datagram(&old, addr(2, 5300));
        assert_eq!(
            pair.server.peer_inbound(peer).map(|s| s.malformed_points),
            points.map(|p| p + u64::from(MALFORMED_WEIGHT)),
            "the stale record is the peer's own and scores"
        );
        assert_eq!(pair.server.totals().rebinds_refused, refused + 1);
        assert_eq!(
            pair.server.session.peer(peer).map(|p| p.addr),
            Some(pair.client_addr)
        );
    }

    /// ADR-8606 residual (a): a plain packet from an address the peer has not validated must not
    /// fail the link or score the peer, including a reliable fragment longer than the link allows.
    /// On 358533475 `FragmentTooLong` is a `LinkFailure` and `deliver` dropped the peer; since
    /// ADR-10077 the packet is held, not applied, until its address validates.
    #[test]
    fn an_unvalidated_overlong_fragment_does_not_drop_or_score_the_peer() {
        let mut r = rig(ServerConfig::default());
        let _ = events(&mut r.server);
        let frag = r.server.conns[&r.peer].conn.max_fragment_bytes();
        let len = u16::try_from(frag + 1).expect("fragment fits a u16 length");
        let mut w = WireWriter::new();
        w.raw(&connected_header(PacketKind::Payload, r.token));
        w.u8(0x01);
        w.u16(50_000);
        w.u8(0x02);
        w.u16(1);
        w.u16(len);
        w.raw(&vec![1; frag + 1]);
        let from = addr(2, 6000);
        let refused = r.server.totals().rebinds_refused;
        r.server.now_ms = r.server.now_ms.max(20);
        r.server.handle_datagram(&w.finish(), from);
        assert_eq!(
            r.server.totals().rebinds_refused,
            refused,
            "the new port was admitted as a candidate"
        );
        assert!(
            r.server.conns.contains_key(&r.peer),
            "an unvalidated over-long fragment must not fail the peer's link"
        );
        assert_eq!(
            r.server.peer_inbound(r.peer).map(|s| s.malformed_points),
            Some(0),
            "an unvalidated packet must not score"
        );
    }

    /// ADR-10614: on a crowded shared uplink the peers that lose go first, each group in id order;
    /// with nobody losing, and without a crowd (or a shared uplink), the order is the id order.
    #[test]
    fn a_shared_uplinks_flush_serves_the_losing_peers_first() {
        let peers = |losing: &[u32]| {
            (1..=6u32)
                .map(|i| (PeerId(i), losing.contains(&i)))
                .collect::<Vec<_>>()
        };
        let ids = |v: &[u32]| v.iter().map(|&i| PeerId(i)).collect::<Vec<_>>();
        let mut order = Vec::new();
        flush_order(peers(&[5, 6]).into_iter(), true, &mut order);
        assert_eq!(order, ids(&[5, 6, 1, 2, 3, 4]));
        flush_order(peers(&[]).into_iter(), true, &mut order);
        assert_eq!(order, ids(&[1, 2, 3, 4, 5, 6]));
        flush_order(peers(&[5, 6]).into_iter(), false, &mut order);
        assert_eq!(order, ids(&[1, 2, 3, 4, 5, 6]));
        flush_order(peers(&[2, 4, 6]).into_iter(), true, &mut order);
        assert_eq!(order, ids(&[2, 4, 6, 1, 3, 5]));
    }

    mod hostile_residuals;
    mod unvalidated_rate;
}

#[cfg(test)]
#[path = "server_payload_compression_tests.rs"]
mod payload_compression_tests;
