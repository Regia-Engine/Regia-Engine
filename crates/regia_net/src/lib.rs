// SPDX-License-Identifier: MPL-2.0
//! `regia_net`: client-server networking for games built on Regia Engine.
//!
//! Phase 1 of the networking line (`docs/master-plan.md` § 3.5b, ADR-1600) is the generic transport
//! and session layer in the table below. Phase 2, game state on top of it, is here too: the network
//! model ([`model`](mod@model), spec 70), entity replication (`replication`,
//! spec 71), relevance (`relevance`, spec 72), client prediction and
//! reconciliation (`predict`, spec 73), snapshot interpolation
//! (`interp`, spec 74) and lag compensation (`lagcomp`, spec 75).
//!
//! | Module | What |
//! |---|---|
//! | [`connection`] | Reliable-ordered and unreliable channels over one UDP flow (acks, resends, fragments, RTT) |
//! | [`handshake`] | Connect request, stateless cookie challenge, join token, accept/deny, session tokens |
//! | [`password`] | Optional host password kept as a salted hash |
//! | [`crypto`] | Transport encryption: Noise NX, sealed records, replay window, server keys (ADR-1901) |
//! | [`server`] / [`client`] | The endpoints a game drives, generic over its [`NetGame`] |
//! | [`session`] | Peer registry, health flags, silence timeout, IP bans; the session lifecycle of spec 77 (`NetSession`) |
//! | [`tick`] | Authoritative tick driver, per-peer input buffers, redundant input bundles |
//! | [`due`] | The input ticks a client hands to the game, marked when handed out before (ADR-20133) |
//! | [`congestion`] / [`rate_limit`] / [`send_clock`] | Loss-driven send budget, reliable cap, send cadence |
//! | [`conditioner`] | Seeded loss / delay / jitter / reorder / burst for tests and `net.conditioner_set` |
//! | [`relay`] / [`join_code`] / [`port_map`] / [`upnp`] / [`discovery`] | Rendezvous and forwarding, join codes, PCP / NAT-PMP / UPnP IGD, LAN announce |
//! | [`status`] | `net.status` / `net.peers` data, the diagnostics overlay and the agent bridge resource |
//! | [`socket`] | Real UDP (buffer read-back and DSCP EF, ADR-7998) and an in-memory loopback network |
//! | `server_host` | The dedicated-server host of spec 76: `server.toml`, pacing, console, health, signals. `join`, `relay_path`, `host_relay` and `TestClock` also build without `ecs` (ADR-10376, ADR-16167) |
//! | [`lobby`] | Lobbies, matchmaking and the lobby-to-session launch of spec 89 (`Lobbies`, `LobbyPlugin`) |
//! | `recorder` | The network recorder of spec 103: a virtual connection, `.netdemo` files, a memory ring |
//! | `voice` | Feature `voice`: voice chat relay and client transport (specs/59, ADR-1911) |
//! | [`rollback`] | Game-owned snapshots, replay from a corrected tick, and a tick-counted visual offset (spec 120 § 9.5) |
//! | [`predict_driver`] | ECS-free client prediction: input and state ring, reconcile, re-run, smoothed correction offset (ADR-16136) |
//!
//! Everything game-specific enters through [`NetGame`]: the game's message set, its per-tick
//! input and its join data are the game's own types implementing [`NetCodec`]. The engine never
//! sees a game rule.
//!
//! ```
//! use regia_net::prelude::*;
//!
//! struct Pong;
//! impl NetGame for Pong {
//!     type Message = Vec<u8>;
//!     type Input = i32;
//!     type JoinData = ();
//!     const GAME_ID: &'static str = "example.pong";
//!     const PROTOCOL_VERSION: u32 = 1;
//! }
//!
//! let net = LoopbackNet::new();
//! let server_socket = net.bind("127.0.0.1:7777".parse().expect("addr")).expect("bind");
//! let client_socket = net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind");
//! let mut server: NetServer<Pong, _> = NetServer::new(server_socket, ServerConfig::default());
//! let mut client: NetClient<Pong, _> = NetClient::connect(
//!     client_socket,
//!     "127.0.0.1:7777".parse().expect("addr"),
//!     ClientConfig::default(),
//!     &(),
//! )
//! .expect("join data fits");
//! for step in 0..20u64 {
//!     client.update(step * 10);
//!     server.update(step * 10);
//! }
//! assert!(client.is_connected());
//! assert_eq!(server.session().len(), 1);
//! ```

// The `#[derive(Replicate)]` expansion names `regia_net` by path; this lets it work inside the
// crate's own tests too.
extern crate self as regia_net;

pub mod bits;
#[cfg(feature = "ecs")]
pub mod bridge;
pub mod client;
pub mod codec;
pub mod conditioner;
pub mod congestion;
pub mod connection;
pub mod crypto;
#[cfg(feature = "ecs")]
mod dense;
pub mod discovery;
pub mod due;
pub mod entropy;
// Replication for a sim outside the ECS (spec 120 § 8.6, ADR-8186).
pub mod external_replication;
mod fast_map;
pub mod flood;
// Schema fingerprints of the versioned files for `cargo xtask check-formats` (ADR-2316).
pub mod formats;
pub mod handshake;
// The interest grid, relevance shape and rate tiers both replication paths share (ADR-8186).
pub mod interest;
#[cfg(feature = "ecs")]
pub mod interp;
pub mod join_code;
#[cfg(feature = "ecs")]
pub mod lagcomp;
pub mod lobby;
pub mod message;
pub mod model;
#[cfg(feature = "ecs")]
pub mod origin;
pub mod password;
pub mod payload;
#[cfg(feature = "ecs")]
pub mod plugin;
pub mod port_map;
#[cfg(feature = "ecs")]
pub mod predict;
#[cfg(feature = "ecs")]
pub mod profile;
pub mod rate_limit;
// Keyed byte-range snapshots and their deltas, batched per recipient on the compute pool (ADR-16100).
pub mod range_delta;
#[cfg(feature = "ecs")]
pub mod recorder;
pub mod relay;
#[cfg(feature = "ecs")]
pub mod relevance;
#[cfg(feature = "ecs")]
pub mod replication;
#[cfg(feature = "ecs")]
pub mod resume;
pub mod rollback;
#[cfg(feature = "ecs")]
pub mod runtime;
mod scalar;
pub mod send;
pub mod send_clock;
pub mod server;
// Both cfgs, so the API snapshot keeps every `ecs` signature and records the ecs-free relay
// helpers as additions (ADR-10376). One declaration would drop `#[cfg(feature = "ecs")]` from
// those signatures.
#[cfg(feature = "ecs")]
pub mod server_host;
#[cfg(not(feature = "ecs"))]
pub mod server_host;
pub mod session;
pub mod settings;
pub mod snapshot_delta;
pub mod socket;
// The ECS-free prediction driver decays its offset with it too (ADR-16136).
mod stable_math;
pub mod status;
pub mod testing;
pub mod tick;
pub mod upnp;
#[cfg(feature = "voice")]
pub mod voice;
pub mod wire;

// App-level transport glue (ADR-2039).
#[cfg(feature = "ecs")]
pub mod link;
// Trust on first use for server keys (ADR-2416).
pub mod known_hosts;
// Outside tests only the dedicated-server host (feature `ecs`) calls it (ADR-8032).
#[cfg(all(windows, any(feature = "ecs", test)))]
#[allow(unsafe_code)]
// Every unsafe block below names its invariants in a SAFETY comment (docs/04-conventions.md § 5).
pub(crate) mod windows_acl;
// Owner-only files on every platform (server identity key, known-hosts store; ADR-4828). Public for
// `regia_agent`'s token, endpoint and audit log on Windows (ADR-5489) and the CLI's signing and
// content-key files (the engine's one owner-only helper, ADR-5616).
pub mod private_file;
// One IPv4 address or one IPv6 /64 for every per-address rule (ADR-3283).
pub mod addr_block;
// Conditioner specs from a command line or the environment (ADR-3075).
pub mod conditioner_spec;
// The DACL walk shared by the Windows secret-file checks; pure, so it is tested on every host
// (ADR-5880).
#[cfg(any(windows, test))]
mod acl_scan;
// UDP socket-buffer and DSCP sockopts (ADR-7998).
mod socket_opts;
// The frozen version probe and the handshake's version stamps (spec 120 § 12.2, ADR-7985).
pub mod version_probe;
// Server input feedback, client clock filter and input lead (spec 120 § 6.4, § 9.1, § 9.2; ADR-8077).
pub mod feedback;
// Lockstep mode: host frames with redundancy, agreed-tick input delay, quorum hash authority
// (spec 120 § 7.1-7.3, § 7.5; ADR-8146).
pub mod lockstep;
// The lockstep server game type's host side: the seat cap, the observer thread and its step clock,
// driving `lockstep::LockstepHost` through its tick API; outside the scanned lockstep module
// (ADR-8558, ADR-8656). Also at `lockstep::server`.
pub mod lockstep_server;
// Desync detection: the game's state hashes, subsystem rows, the probe, the injection hook
// (spec 120 § 7.6; ADR-8211).
pub mod desync;
// NAT traversal from the game socket: candidates, paced checks, nomination (spec 120 § 10.7,
// ADR-8340).
pub mod nat;
// Automatic client reconnect after a timeout: the backoff timeline (spec 120 § 10.3, ADR-8352).
pub mod reconnect;
// Per-peer inbound rate buckets, flood timer and malformed leak on the server (ADR-8181).
pub mod inbound;
// The host check before hosting: port-forward self-check and uplink capacity (spec 120 § 10.7,
// ADR-8370).
pub mod host_check;
// Client capture with timing and its replay (spec 120 § 15.5, ADR-8221).
pub mod capture;
pub mod match_save;

// Warm successors for replication games: the successor journal and its shadow world (spec 120
// § 10.5, ADR-8853).
pub mod migration;
// The hand-off of a migrating replication game: rosters, tickets and the promoted server (spec 120
// § 10.5, ADR-8901).
pub mod handoff;
// Browser game transports: WebTransport datagrams, WSS fallback, the native gateway's forwarding
// core and hub admission (spec 141 § 7, ADR-11331).
pub mod web;

pub use client::{ClientConfig, ClientEnd, ClientEvent, ClientState, NetClient};
pub use conditioner::{CONDITIONER_PROFILES, ConditionerConfig, ConditionerStats, NetConditioner};
pub use conditioner_spec::{CONDITIONER_ENV, CONDITIONER_SEED_ENV};
pub use connection::{Channel, LinkConfig, LinkStats, SendError};
pub use crypto::{CryptoError, CryptoMode, ServerIdentity, ServerKey};
pub use fast_map::{FastHasher, FastMap};
pub use handshake::{DenyReason, DisconnectReason, PeerRole};
pub use inbound::InboundRateConfig;
#[cfg(feature = "ecs")]
pub use link::{LinkClock, LinkEvent, LinkInterpolationPlugin, LinkOptions, NetLink, NetLinkPlugin};
pub use payload::{NetCodec, NetGame, REGIA_NET_WIRE_VERSION, protocol_id};
pub use rollback::{RollbackCounters, RollbackError, RollbackLog, VisualOffset};
pub use server::{
    AdoptError, DisplayNameCheck, NetServer, RejectKind, ServerConfig, ServerEvent, TransportTables,
};
pub use session::{HealthPolicy, PeerId};
pub use snapshot_delta::{
    DecodedSnapshot, EncodeReport, EntitySnapshot, FieldDef, FieldKind, FieldValue, RecordSelection, Seq,
    SiblingPlan, SnapshotDecoder, SnapshotEncoder, SnapshotError, SnapshotSchema, WorldSnapshot,
};
pub use socket::{
    DEFAULT_RECV_BUFFER_BYTES, DEFAULT_SEND_BUFFER_BYTES, DSCP_EF_TOS, MAX_SOCKET_BUFFER_BYTES,
    SERVER_SEND_BUFFER_MAX_BYTES, SERVER_SEND_BUFFER_MIN_BYTES, SERVER_SEND_BUFFER_PER_PEER_BYTES,
    SocketBufferReport, SocketBufferSettings, server_send_buffer_bytes,
};
pub use socket::{DatagramSocket, LoopbackNet, LoopbackSocket, UdpTransport};
pub use status::{
    DiagnosticsOverlay, EndpointReport, MAX_REJECTION_PEERS, NetAgentState, NetStatus, PeerRejections,
    PeerRow, RejectionsByPeer, ServerTables,
};
pub use tick::{BUNDLE_HEADER_BYTES, MAX_INPUT_BUNDLES_PER_SEND, MAX_RELIABLE_INPUT_BYTES};
pub use tick::{TickClock, TickDriver, TickInputs};
pub use wire::{WireError, WireReader, WireWriter};

pub use bits::{BitReader, BitWriter, DecodeError};
pub use codec::{CodecContext, ReplicateCodec};
#[cfg(feature = "ecs")]
pub use interp::{
    EcsContactLeadEntity, EcsContactLeadReport, InterpProfile, InterpolateAppExt, NetContactLead,
    NetDrawnViewTick, NetInterpProfile, NetInterpolation, NetInterpolationPlugin, NetPendingDespawn,
    NetStarved, NetViewTick, contact_lag_offset_m, drawn_view_tick, ecs_contact_lead_report, net_interpolate,
};
#[cfg(feature = "ecs")]
pub use lagcomp::{
    BitTest, ClaimInvalid, ClaimVerdict, HitAttach, HitClaim, HitClaimPolicy, HitFilter, HitShape,
    HitShapeKind, HitShapes, LagCompBits, LagCompEcho, LagCompEchoLog, LagCompEchoPlugin, LagCompError,
    LagCompHistory, LagCompJointSource, LagCompOcclusion, LagCompPlugin, LagCompProjectile, LagCompWindows,
    LagCompensated, LagCompensation, LagHit, NoLagCompensation, PoseSource, RewoundPredicate, RewoundView,
    ShooterWindow, set_shooter_rtt,
};
#[cfg(feature = "ecs")]
pub use lobby::{Lobbies, LobbyPlugin};
pub use lobby::{LobbyBackend, LocalLobbyHub, Matchmaker};
// The message wire trait is core (ADR-8501); the App extension, the sender and the delivery
// resource are `ecs`.
pub use connection::PeerPacing;
pub use message::{
    BroadcastMessage, Direction, NetMessage, NetSendError, PausedDelivery, ToOwnerMessage, ToServerMessage,
    ValidateContext, Verdict,
};
#[cfg(feature = "ecs")]
pub use message::{NetMessageAppExt, NetMessages, NetSender};
#[cfg(feature = "ecs")]
pub use model::NetInterrupted;
pub use model::{
    LocalPeer, NetId, NetMode, NetOwnedLocally, NetOwner, NetPlayer, NetPlayerId, NetRole, NetTick,
    NetTickFrac, has_authority, is_locally_controlled, is_locally_controlled_owned,
};
#[cfg(feature = "ecs")]
pub use model::{NetOwnerLink, offline, on_client, on_server, with_local_players};
#[cfg(feature = "ecs")]
pub use plugin::{NetPlugin, NetSet};
#[cfg(feature = "ecs")]
pub use predict::{
    EntityTolerance, InputCommand, MotionMode, NetClock, NetInput, NetInputAppExt, NetPredictedSpawnRejected,
    NetPredictionKey, NetResimulating, NetVisualChild, NetVisualOffset, PredictAppExt, Predicted,
    PredictedScheduleExt, PredictedUpdate, PredictedValues, PredictionCx, PredictionKey,
    PredictionStatusChanged, TickDrivenMotion, Tolerance, add_net_input, add_predicted_systems,
    clear_rules_hashes, net_predict, predict, predict_entity_tolerance, predict_local_writes,
    prediction_status, report_rules_hashes,
};
#[cfg(feature = "ecs")]
pub use profile::{
    InterpolationMode, NetProfile, NetProfileRef, NetProfiles, ProfileError, RateTier, RateTiers,
    RelevanceShape,
};
#[cfg(feature = "ecs")]
pub use regia_macros::Replicate;
#[cfg(feature = "ecs")]
pub use relevance::{
    GrantTarget, NetGroupVisibility, NetInterest, NetRelevanceAppExt, NetRelevanceFilter, NetViewpoint,
    NetVisibility, RelevanceStage, RelevanceVerdict, add_net_relevance_filter, install_net_interest,
    net_grant_relevance,
};
#[cfg(feature = "ecs")]
pub use replication::{
    Audience, NetAsleep, NetChanged, NetChangedEvents, NetCombatHeat, NetEvents, NetGroups, NetSleep, NetVec,
    NotifyWhen, ReplicateAppExt, ReplicateOptions, Replicated, TransformReplication, net_note_combat,
    net_resend, net_teleport, net_wake,
};
#[cfg(feature = "ecs")]
pub use resume::{GraceHook, GraceVerdict, NetGraceHook, NetResumeState};
#[cfg(feature = "ecs")]
pub use session::net_session::{NetSessionEvents, NetSessionPlugin, SessionAppExt};
pub use session::{
    DEFAULT_RULES_TRANSFER_MAX_BYTES, MAX_RULES_CHUNK_BYTES, MAX_RULES_TRANSFER_CAP_BYTES, PeerTimeout,
    PendingRulesActivation, RULES_TRANSFER_WIRE_VERSION, RulesApplyResult, RulesMismatchEvent, RulesPayload,
    RulesSyncState, RulesTransferError, RulesTransferStatus, TimeoutPolicy, rules_bytes_hash,
    rules_payload_digest,
};
#[cfg(feature = "ecs")]
pub use session::{NetSession, SessionRules};
pub use settings::{
    LagCompSettings, MIN_NET_PROTOCOL_VERSION, NET_PROTOCOL_VERSION, NetSettings, PredictionSettings,
    StateChannel, TieredPredictionSettings,
};

/// The common imports for a game using `regia_net`.
pub mod prelude {
    pub use crate::{
        Channel, ClientConfig, ClientEnd, ClientEvent, ClientState, ConditionerConfig, DatagramSocket,
        DenyReason, DisconnectReason, LoopbackNet, NetAgentState, NetClient, NetCodec, NetGame, NetServer,
        PeerId, PeerRole, RejectKind, ServerConfig, ServerEvent, TickClock, TickInputs, UdpTransport,
        WireError, WireReader, WireWriter,
    };
}

// `#[derive(NetMessage)]` (spec 70 § 6.1, ADR-2415). The derive lives in the macro namespace, the
// trait of the same name in the type namespace, so both import as `regia_net::NetMessage`.
pub use regia_macros::NetMessage;
// Replicated asset handles: the asset-server context of the codec (spec 71 § 3, ADR-2415).
#[cfg(feature = "ecs")]
pub mod assets;
// Net profiles through the asset server: `engine://net/profiles/` and cooked `.netprofile.ron` (ADR-7232).
#[cfg(feature = "ecs")]
pub mod profile_assets;
pub mod quic;
// Path validation of address changes, both endpoints (ADR-8299; RFC 9000 §§ 8-9).
pub mod path;

pub use due::{DueTick, DueTicks};
pub use feedback::{ClockRateState, InputTiming, LinkFeedback};
#[cfg(feature = "net-quic")]
pub use quic::{QuicDatagramSocket, QuicListener, QuicSocketControl};
pub use quic::{QuicStatus, quic_enabled, quic_error_code, quic_status};
// Spec 77 § 6.2 (ADR-7212): the travel marker games add to team or score entities.
#[cfg(feature = "ecs")]
pub use session::travel::NetPersistAcrossTravel;

// Spec 120 § 14 (ADR-7954): address join codes, the LAN announcer and the store-ticket hook.
pub use address_join::{
    ADDRESS_JOIN_IPV4_CHARS, ADDRESS_JOIN_IPV6_CHARS, ADDRESS_JOIN_TTL_DEFAULT_S, AddressJoin,
    AddressJoinError, decode_address_join, encode_address_join, mint_address_join,
};
pub use discovery::{DiscoveryConfig, DiscoveryHub, LanAnnouncer, LanSendError, LanSocket};
pub use ticket::{JoinTicketCheck, TicketRefused, TicketVerdict};

// Address join codes and the store-ticket hook (spec 120 § 14, ADR-7954).
// Declared after the re-exports: rustfmt sorts a module into the `quic` group
// and would reorder that group.
pub mod address_join;
pub mod ticket;

// Transport v2 framing: varints, truncated packet numbers, acknowledgment frames with ranges
// (spec 120 § 4.1, ADR-8184).
pub mod ack;
pub use connection::ReceiveTimestamp;
// Path MTU discovery: DPLPMTUD probes, search and black-hole detection (spec 120 § 4.3, ADR-8300).
pub mod pmtud;
pub use pmtud::MtuSearch;
// Transport v2 rate controller, pacer and shared uplink (spec 120 § 4.2, ADR-8301).
pub mod cc;
pub use cc::{RateConfig, RateController, RateState, RoundSample, SharedUplink};
/// Whether this build has the ECS half (feature `ecs`, spec 120 § 3.2): a test built on the core
/// (`--no-default-features`) asserts `false` to prove what it exercised links no ECS (ADR-8558).
pub const ECS_FEATURE: bool = cfg!(feature = "ecs");
// Unconfirmed resume tickets and reconnect tokens, kept for a retry until the client confirms (ADR-8623).
mod retry_tokens;
// Pre-proof answers shared fairly between source prefixes, refunded on proof (spec 120 § 11.4, ADR-8718).
mod answer_share;
// Per-address slots held for players that left holding a reconnect ticket (ADR-8733).
mod address_hold;
// Pending one-round-trip resumes, ordered by flight number (ADR-8858 A1, A3-A5; ADR-8902).
mod resume_register;
// Published external replication stats for agents: `net.external_stats` (KI-NT-012, ADR-8892).
pub use external_replication::NetExternalStats;
// Contact-lead drawn pose blending for remote entities in contact with predicted bodies (ADR-17379).
pub use external_replication::{
    ContactLeadConfig, ContactLeadEntityReport, ContactLeadSnapshot, ContactLeadStats, ContactLeadStatsEntry,
    NetContactLeadStats, bounded_view_time_with_lead, contact_approach_weight,
};
// One shared predicted base for every seat, with each seat's differences as data (ADR-16965).
pub mod shared_base;
pub use shared_base::NetSharedBaseStats;
// Per-peer connection quality, grade and operator stats rows (spec 120 § 13; ADR-8182).
pub mod quality;
pub mod stats;
pub use quality::{GradeLimits, LinkGrade, PeerQuality};
// The wire 7 reservations of the multiplayer pause: the runtime's pause frame and the fuzz entry of
// every wire 7 reservation (spec 124 § 17, ADR-10449).
pub mod pause_wire;
// The multiplayer pause of a server-run world: authority, mirror, record codecs and the paused pump
// (spec 124 § 7, ADR-11572).
pub mod pause;
// Spreading a poll's unreliable datagrams over their lifetime on a path that loses a burst's tail
// (ADR-12283).
mod spread;
// The packet journal: sent and received frames opened into bit-sized field trees, with per-entity
// call counts and bandwidth (ADR-13396).
#[cfg(feature = "ecs")]
pub mod packet_view;
// Spectator connections: their own cap, a delayed feed and no input (wire 7 N-27, ADR-11576).
pub mod spectator;
pub use spectator::SpectatorStatus;
// Per-source backoff after wrong host passwords (ADR-14597).
pub mod password_backoff;
pub use password_backoff::{PasswordBackoff, PasswordBackoffStatus};
// The ECS-free client prediction driver: a fixed ring of inputs and predicted states, reconcile,
// re-run and the rendered correction offset over a game-supplied step (spec 120 § 9.5,
// ADR-16136).
pub mod predict_driver;
pub use predict_driver::{
    BodyPredictionCandidate, BodyPredictionPolicy, BodyPredictionPolicyError, BodyPredictionRefusal,
    BodySetMember, BodySetSelection, DEFAULT_BODY_PREDICTION_CAP, DEFAULT_BODY_PREDICTION_DEPTH,
    DEFAULT_BODY_PREDICTION_QUIET_TICKS, DriverSettings, DriverStats, MAX_BODY_PREDICTION_CAP,
    MAX_BODY_PREDICTION_DEPTH, MAX_BODY_PREDICTION_QUIET_TICKS, PoseOffset, PredictedSim, PredictionDriver,
    Reconcile as DriverReconcile, select_body_prediction_set,
};

// Shared short-arc rotation and wrapped-angle blends for every interpolator and the rewound hit
// poses (ADR-16168).
pub mod orient;

// A listen server's in-process player and the hybrid in-process + remote socket (ADR-16182).
pub use server::{LOCAL_SEAT_INBOX_MESSAGES, LocalSeatError};
pub use session::LOCAL_SEAT_ADDR;
pub use socket::{
    HYBRID_LOCAL_PREFIX, HYBRID_LOCAL_QUEUE_DATAGRAMS, HybridCounters, HybridSocket, is_hybrid_local,
};
pub use status::LocalSeatStatus;

// Opt-in playtest telemetry recorders, the `.rgnt` file ring and the summarizer (ADR-16174).
pub mod playtest;

// Repeat-offender escalation: strikes per address block for removals over abuse, then timed bans
// (ADR-16173).
pub mod abuse;
pub use abuse::AbusePolicy;
// Build and schema checks at the handshake, the compatible-build list and the typed refusal
// (ADR-16185).
pub mod build_check;
pub use build_check::{RefusalReason, VersionExtension};
// Ordered per-client encode jobs, their time budget and the agent report (ADR-16441).
pub mod encode_jobs;
pub use encode_jobs::{EncodeJobReport, EncodeJobSample, EncodeJobsEntry, NetEncodeJobs};
// Per-connection client-server input delay policy and controller (spec 120 addendum A1,
// ADR-16447).
pub mod input_delay;
pub use input_delay::{
    INPUT_DELAY_CALM_MS, InputDelayController, InputDelayError, InputDelayPolicy, MAX_INPUT_DELAY_TICKS,
};
// Player-felt netcode state, non-silent rules-mismatch prediction status and play-feel metrics
// (ADR-17195).
pub mod play_feel;
pub use play_feel::{PlayFeelMetrics, PredictionRunState, PredictionStatus, RulesHashState};
// A server-wide cap on what one flush hands the socket, carried over in a fixed order (ADR-16964).
pub mod flush_budget;
pub use flush_budget::{FlushBudget, FlushBudgetStatus};
// Opt-in compression of large server-authored messages, bounded on decode (ADR-16964).
pub mod payload_compress;
pub use payload_compress::{
    COMPRESSED_PAYLOAD_LAYOUT, COMPRESSED_PAYLOAD_VERSION, PayloadCompression, PayloadCompressionStats,
    PayloadCompressionStatus, PayloadDecompressError, compress_payload, decompress_payload,
};
// Frame-independent network I/O pump and host-side slow-seat health and degradation (ADR-17190).
pub mod io_pump;
pub use io_pump::{
    ClientIoHandle, DEFAULT_IO_PUMP_INTERVAL_MS, IoPumpConfig, IoPumpStats, MAX_PUMP_ACK_AHEAD_TICKS,
    MAX_STALL_INPUT_RESENDS,
};
pub mod slow_seat;
pub use slow_seat::{SeatHealth, SeatTransportSample, SlowSeatDecision, SlowSeatPolicy, SlowSeatState};

pub mod presentation;
pub use presentation::{
    DEFAULT_PRESENTATION_TIMEOUT_MS, PresentationBarrier, PresentationGate, PresentationOpening,
    PresentationSeat, PresentationStatus,
};
