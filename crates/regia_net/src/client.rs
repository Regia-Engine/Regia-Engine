// SPDX-License-Identifier: MPL-2.0
//! The client endpoint.
//!
//! [`NetClient`] runs the handshake (retrying requests until accepted, denied or timed out), then
//! carries game messages and redundant input bundles to the server and keeps an estimate of the
//! server's tick from the tick syncs the server sends. Like the server it is driven by
//! [`NetClient::receive`] / [`NetClient::flush`] with an explicit millisecond clock.

use std::collections::VecDeque;
use std::marker::PhantomData;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::build_check::{RefusalReason, VersionExtension};
use crate::capture::{CaptureError, CaptureRecord, CaptureTap, ReplayFeed};
use crate::conditioner::{ConditionerConfig, NetConditioner};
use crate::connection::{Channel, Connection, LinkConfig, SendError};
use crate::crypto::{
    self, CRYPTO_VERSION, ClientHandshake, CryptoError, CryptoMode, KeyInit, KeyReply, NOISE_PATTERN,
    PLAIN_VERSION, RESUME_INIT_BYTES, RESUME_INIT_UNANSWERED_SENDS, RekeyPolicy, ResumeCredential,
    ResumeFlight, ResumeHello, ResumeInit, ResumeReply, ResumeRetry, SEALED_RESERVED_HEADER_BYTES,
    SealedHeader, SealedKind, SecureLink, ServerKey,
};
use crate::due::{DeliveredTicks, DueTicks};
use crate::feedback::{
    ClockFilter, ClockRateState, FEEDBACK_WINDOW_MS, InputTiming, LeadController, LeadFeedbackArgs,
    LinkFeedback, RateRegime,
};
use crate::handshake::{
    Accept, CONNECTED_HEADER_BYTES, Challenge, ChallengeResponse, ConnectRequest, Deny, DenyReason,
    DisconnectReason, JoinToken, MAX_JOIN_DATA_BYTES, PacketKind, PeerRole, RESUME_TICKET_BYTES,
    connected_header, fresh_secret, split_datagram,
};
use crate::password::prove;
use crate::path::{CandidateLimiter, PathState};
use crate::payload::{NetCodec, NetGame, protocol_id};
use crate::payload_compress::{COMPRESSED_PAYLOAD_VERSION, decompress_payload};
use crate::quality::{GradeChange, InputTotals, LinkGrade, PeerQuality, QUALITY_SAMPLE_MS, QualityTracker};
use crate::server::{
    LANE_CLOCK, LANE_COMPRESS_ACCEPT, LANE_GAME, LANE_GAME_COMPRESSED, LANE_INPUT, LANE_INPUT_RELIABLE,
    LANE_LINK_FEEDBACK, LANE_TICK_SYNC, RELIABLE_INPUT_CHANNEL,
};
use crate::session::{PeerId, PeerTimeout};
use crate::socket::{DatagramSocket, MAX_DATAGRAM_BYTES};
use crate::status::{CryptoStatus, EndpointReport, EndpointTotals, NetAgentState, NetStatus};
use crate::tick::{InputBundle, InputHistory, encode_reliable_input};
use crate::version_probe::{
    MismatchSide, PROBE_RESEND_MS, PROBE_WAIT_MS, ProbeAnswer, ProbeRequest, VersionMismatchReport,
    VersionStamp, is_probe_answer,
};
use crate::wire::{WireError, WireReader, WireWriter};

/// Messages of one channel one `receive` delivers at most. Past it unreliable messages are dropped;
/// a reliable one ends the connection.
pub const MAX_MESSAGES_PER_RECEIVE: u32 = 8192;
/// Bytes one `receive` decompresses at most (ADR-16964): four of the largest reliable messages.
/// DEFLATE can expand a thousandfold, so without it a hostile server fills this client's memory
/// from a few megabytes of traffic. Past it the connection ends.
pub const MAX_DECOMPRESSED_BYTES_PER_RECEIVE: usize = 64 * 1024 * 1024;

/// Furthest a tick sync may lead the estimate, in seconds of ticks.
const MAX_TICK_SYNC_JUMP_S: u64 = 10;

/// Whether a sync of `tick` leads `estimate` by more than a real clock can.
fn sync_too_far(tick: u64, estimate: u64, tick_rate_hz: u32) -> bool {
    tick.saturating_sub(estimate) > u64::from(tick_rate_hz.max(1)) * MAX_TICK_SYNC_JUMP_S
}

/// The longest gap between two polls of a connecting client that counts fully against its connect
/// timeout; a longer stall counts only this much (`credit_connect_stall`).
const CONNECT_STALL_MS: u64 = 1_000;

/// How long a due clock stamp waits for a datagram the client sends anyway (a tick's input or
/// acknowledgment) before it leaves on its own, milliseconds (ADR-10200): one quality sample.
const CLOCK_RIDE_WAIT_MS: u64 = QUALITY_SAMPLE_MS;

/// Age at which the server may have forgotten a handshake attempt, in milliseconds (ADR-4929):
/// a cookie stays valid for at least one `COOKIE_BUCKET_MS` after it was minted, a half-open key
/// exchange for `PENDING_TTL_MS`. Two seconds below both leave room for the next packet to arrive.
pub const HANDSHAKE_REFRESH_MS: u64 = 8_000;

/// Times one connect starts its handshake over with a fresh nonce because the server may have
/// forgotten the attempt (ADR-4929). Past it the client keeps resending until the timeout.
pub const MAX_HANDSHAKE_RESTARTS: u32 = 2;

const _: () = assert!(
    HANDSHAKE_REFRESH_MS < crate::handshake::COOKIE_BUCKET_MS
        && HANDSHAKE_REFRESH_MS < crypto::PENDING_TTL_MS
);

/// Client settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    /// Display name sent in the join token.
    pub name: String,
    /// Player or spectator.
    pub role: PeerRole,
    /// This build's id (the server may require a match).
    pub build: String,
    /// Password for a private server.
    pub password: Option<String>,
    /// Channel tuning.
    pub link: LinkConfig,
    /// Outbound network conditioner (off by default).
    pub conditioner: ConditionerConfig,
    /// Most unacknowledged inputs repeated in every input packet (1..=32). An input the server
    /// acknowledged is not repeated again, and a measured loss that needs more copies for 0.1 %
    /// residual loss raises it (spec 120 § 6.1, ADR-8312). Default 32: every unacknowledged input
    /// while one bundle holds it.
    pub input_redundancy: usize,
    /// Give up connecting after this long, in milliseconds.
    pub connect_timeout_ms: u64,
    /// Resend handshake packets this often, in milliseconds.
    pub handshake_resend_ms: u64,
    /// Silence from the server after which the client gives up, in milliseconds.
    pub timeout_ms: u64,
    /// Silence before interruption, milliseconds.
    pub interrupt_ms: u64,
    /// Admission grace before the first game datagram, milliseconds.
    pub start_grace_ms: u64,
    /// When the link is encrypted. The default requires it for a non-loopback server (ADR-1901).
    pub crypto: CryptoMode,
    /// The server's public key. When set, the link must be sealed under exactly this key, on
    /// loopback too; without it the client takes any key, which stops a listener but not an
    /// attacker in the middle.
    pub server_key: Option<ServerKey>,
    /// When this client moves its sending key on (ADR-2416). The server's records are followed
    /// whatever this says.
    pub rekey: RekeyPolicy,
    /// The resume ticket of an earlier connection to this server ([`NetClient::resume_ticket`]),
    /// presented in the join so the server binds this connection to the old `PeerId` (spec 120
    /// § 10.3). `None` joins as a new peer.
    pub resume: Option<[u8; RESUME_TICKET_BYTES]>,
    /// The resumption credential of an earlier sealed connection to this server
    /// ([`NetClient::resumption`]): the connect starts with a one-round-trip `ResumeInit` instead
    /// of a `ConnectRequest` (wire 6, ADR-8858). Set [`ClientConfig::resume`] from the same
    /// connection too: a server that refuses the resume answers a challenge, and the full
    /// handshake that follows presents that ticket. Holds a secret, so it is never serialized.
    #[serde(skip)]
    pub resumption: Option<ResumeCredential>,
    /// What [`NetClient::due_input_ticks`] does when the tick estimate jumps back to or before a
    /// tick it already returned (a server that came back from a stall). `true`, the default,
    /// restarts at the new target: some ticks are returned a second time and take a fresh input,
    /// so inputs resume at once (ADR-16146); [`NetClient::due_ticks`] marks those repeats with
    /// [`DueTick::redelivered`](crate::DueTick::redelivered) so the game can apply each tick once
    /// (ADR-20133). `false` returns each tick at most once per connection:
    /// no tick is due, and no input is sent, until the target passes the last tick returned
    /// (ADR-17262). Turn it off for a game whose own input or prediction records rely on a tick
    /// coming once.
    pub restamp_after_clock_step: bool,
}

impl ClientConfig {
    /// Sets the common silence policy without changing handshake deadlines.
    pub fn with_timeouts(mut self, policy: crate::session::TimeoutPolicy) -> Self {
        self.timeout_ms = policy.timeout_ms;
        self.interrupt_ms = policy.interrupt_ms;
        self.start_grace_ms = policy.start_grace_ms;
        self
    }
    /// Sets [`ClientConfig::restamp_after_clock_step`].
    pub fn with_restamp_after_clock_step(mut self, restamp: bool) -> Self {
        self.restamp_after_clock_step = restamp;
        self
    }
    /// The effective policy for this endpoint, with every value clamped into range
    /// ([`crate::session::TimeoutPolicy::sanitized`]).
    pub fn timeouts(&self) -> crate::session::TimeoutPolicy {
        crate::session::TimeoutPolicy {
            timeout_ms: self.timeout_ms,
            interrupt_ms: self.interrupt_ms,
            start_grace_ms: self.start_grace_ms,
        }
        .sanitized()
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        let timeout = crate::session::TimeoutPolicy::default();
        Self {
            name: "player".into(),
            role: PeerRole::Player,
            build: String::new(),
            password: None,
            // The upstream essential floor is 16 KiB/s (spec 120 § 4.2 item 4).
            link: LinkConfig {
                rate: crate::cc::RateConfig::client(),
                ..LinkConfig::default()
            },
            conditioner: ConditionerConfig::default(),
            input_redundancy: crate::tick::MAX_BUNDLE_INPUTS,
            connect_timeout_ms: 5_000,
            handshake_resend_ms: 250,
            timeout_ms: timeout.timeout_ms,
            interrupt_ms: timeout.interrupt_ms,
            start_grace_ms: timeout.start_grace_ms,
            crypto: CryptoMode::default(),
            server_key: None,
            rekey: RekeyPolicy::default(),
            resume: None,
            resumption: None,
            restamp_after_clock_step: true,
        }
    }
}

/// Why a client stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEnd {
    /// The server refused the join.
    Denied {
        /// Why.
        reason: DenyReason,
        /// Server's detail text.
        detail: String,
    },
    /// The connection ended.
    Disconnected(DisconnectReason),
    /// No answer within the connect timeout.
    ConnectTimeout,
    /// The game closed the client.
    Closed,
    /// The key exchange could not start, or the sealed link could not be opened. A plain
    /// challenge is not this end: it is unauthenticated, so a client that requires a seal counts
    /// it and keeps waiting.
    EncryptionUnavailable,
    /// The server proved a key that is not the pinned one. No secret was sent.
    ServerKeyMismatch,
}

impl ClientEnd {
    /// Lowercase code for logs and the agent protocol.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Denied { reason, detail }
                if *reason == DenyReason::InvalidJoin && detail == crate::ticket::TicketRefused::CODE =>
            {
                crate::ticket::TicketRefused::CODE
            }
            Self::Denied { reason, .. } => reason.as_str(),
            Self::Disconnected(reason) => reason.as_str(),
            Self::ConnectTimeout => "connect_timeout",
            Self::Closed => "closed",
            Self::EncryptionUnavailable => "encryption_unavailable",
            Self::ServerKeyMismatch => "server_key_mismatch",
        }
    }
}

/// Connection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    /// Handshaking.
    Connecting,
    /// Accepted.
    Connected {
        /// Our peer id.
        peer: PeerId,
    },
    /// Stopped; the client will not reconnect by itself.
    Ended(ClientEnd),
}

/// Something that happened on the client.
#[derive(Debug, Clone)]
pub enum ClientEvent<G: NetGame> {
    /// The server has been silent for the interruption interval; the connection is retained.
    PeerInterrupted,
    /// Authentic traffic returned after an interruption.
    PeerRestored,
    /// The server accepted us.
    Connected {
        /// Our peer id.
        peer: PeerId,
        /// The server's tick rate.
        tick_rate_hz: u32,
    },
    /// The client stopped (denied, disconnected, timed out).
    Ended(ClientEnd),
    /// A game message from the server.
    Message {
        /// On which channel.
        channel: Channel,
        /// The message.
        message: G::Message,
    },
    /// The server refused the join with `protocol_mismatch`, and this says which side is older
    /// (spec 120 § 12.2, ADR-7985). It follows the [`ClientEvent::Ended`] of the refusal: at once
    /// when the deny carried the server's version stamp, otherwise after the version probe was
    /// answered or [`crate::version_probe::PROBE_WAIT_MS`] passed without an answer (a server
    /// that predates the probe, so older than this build).
    VersionMismatch {
        /// The server's game version text (its wire and protocol versions when it set none);
        /// `None` when the server predates the probe.
        server_game_version: Option<String>,
        /// This build's game version text (the same fallback).
        ours: String,
        /// `Some(true)`: the server is older; `Some(false)`: this client is (update the game);
        /// `None`: the versions do not say (same versions with other content, another game).
        server_is_older: Option<bool>,
        /// Which side is older, as a code (`client_older`, `server_older`, `content_differs`,
        /// `unordered`).
        side: MismatchSide,
        /// The line to show the player.
        message: String,
    },
    /// The server reports this client's inputs arriving after their ticks (the p5 arrival margin
    /// went below zero; spec 120 § 6.4, ADR-8077). The input lead has already been raised; the
    /// event fires once per late spell and is for diagnostics and HUDs.
    InputsLate {
        /// The reported 5th percentile arrival margin, ticks (negative).
        margin_p5: i32,
    },
    /// The connection grade of the link to the server changed (spec 120 § 13.1, ADR-8182): with
    /// hysteresis, and `Interrupted` once per outage. [`NetClient::quality`] has the signals
    /// behind it, including the upstream loss and input lateness the server reported.
    QualityChanged {
        /// The grade shown before.
        from: LinkGrade,
        /// The grade shown now.
        to: LinkGrade,
    },
}

/// A version probe this client sends after a stamp-less `protocol_mismatch` deny.
#[derive(Debug, Clone, Copy)]
struct ProbeWait {
    nonce: u64,
    started_ms: u64,
    last_sent_ms: Option<u64>,
}

/// One resume flight of a connect attempt (ADR-8858).
struct ResumeAttempt {
    flight: ResumeFlight,
    credential: ResumeCredential,
    /// The cookie of the server's `ResumeRetry`, sent back with the same flight.
    cookie: Option<[u8; 16]>,
    /// `ResumeInit` datagrams sent so far.
    sends: u32,
    /// The server answered a `ResumeRetry`: it reads wire 6, so no `ConnectRequest` is needed
    /// beside the flight.
    answered: bool,
    /// The server answered a `Challenge`: the resume is refused (or raced), the full handshake
    /// runs, and the flight is only kept for a `ResumeReply` that still opens.
    refused: bool,
}

/// Where the resume of a connect attempt stands.
enum ResumeStage {
    /// Not started: the first handshake datagram decides.
    Idle,
    /// A flight is out.
    Flying(Box<ResumeAttempt>),
    /// No resume (no credential, a plain link, a path too small), or it is over.
    Off,
}

/// How far the key exchange got.
enum ClientKeys {
    /// No exchange: plain, or the challenge has not arrived.
    Plain,
    /// `KeyInit` is on its way.
    Exchanging(Box<ClientHandshake>),
    /// The link is sealed.
    Sealed(Box<SecureLink>),
}

/// Evidence that the first input sends are waiting on an unmeasured uplink.
#[derive(Clone, Copy)]
enum InputStartup {
    Waiting,
    Queued,
    Settled,
}

impl InputStartup {
    fn limits_copies(
        &mut self,
        conn: &Connection,
        now_ms: u64,
        bound: Option<f64>,
        tick_ms: f64,
        capacity: Option<f64>,
    ) -> bool {
        let Some(bound) = bound.filter(|_| capacity.is_none()) else {
            *self = Self::Settled;
            return false;
        };
        if matches!(self, Self::Settled) {
            return false;
        }
        // A delayed return alone can be the initial downstream burst. Without an outbound
        // queue sample, allow the transport's first-ACK starvation interval and two round trips.
        let overdue = (2.0 * (bound + tick_ms)).max(crate::cc::UPLINK_STARVED_MS as f64);
        *self = match (*self, conn.minimum_round_trip_ms()) {
            (_, Some(rtt)) if rtt - rtt.min(bound) < crate::cc::QUEUE_DELAY_THRESHOLD_MS => Self::Settled,
            (Self::Waiting, Some(rtt)) => {
                if rtt >= overdue || conn.out_queue_ms() >= crate::cc::QUEUE_DELAY_THRESHOLD_MS {
                    Self::Queued
                } else {
                    Self::Settled
                }
            }
            (Self::Waiting, None) if conn.unanswered_ms(now_ms) as f64 >= overdue => Self::Queued,
            (phase, _) => phase,
        };
        matches!(self, Self::Queued)
    }
}

/// The client. See the module docs.
pub struct NetClient<G: NetGame, S: DatagramSocket> {
    presentation_capable: bool,
    presentation_offer: Option<u32>,
    // An adjacent load's late callback can arrive between the current one and the offer.
    // Keep both ids, even when a server without this feature never sends an offer.
    presented_levels: [Option<u32>; 2],
    socket: S,
    server: SocketAddr,
    config: ClientConfig,
    join_data: Vec<u8>,
    client_nonce: u64,
    started_ms: Option<u64>,
    /// The last `receive` while connecting, for the stall credit (`CONNECT_STALL_MS`).
    last_poll_ms: Option<u64>,
    /// When this attempt sent its first connect request: no cookie of it is older.
    attempt_sent_ms: Option<u64>,
    /// When this attempt sent its first key init: the server's half-open exchange is not older.
    key_init_sent_ms: Option<u64>,
    /// Fresh attempts this connect started (at most `MAX_HANDSHAKE_RESTARTS`).
    restarts: u32,
    last_handshake_ms: Option<u64>,
    /// The `receive` before the current one: a reply read now was not in the socket then.
    prev_poll_ms: Option<u64>,
    /// Override of the silence timeout toward the server (ADR-16453).
    server_timeout: PeerTimeout,
    /// When the handshake flight now going out was first sent (ADR-10096): the earliest send the
    /// next answer that moves the handshake on can be an answer to. A replaced challenge or
    /// cookie does not move it.
    flight_sent_ms: Option<u64>,
    /// The shortest handshake round trip of this connect, by its lower bound: from a flight's
    /// first send to the last poll that did not yet hold its answer (ADR-10096).
    handshake_rtt_ms: Option<u64>,
    /// The one-way delay the accept anchored the clock with, until the connection has a round
    /// trip of its own (ADR-10096).
    handshake_one_way_ms: f64,
    /// Whether the initial input sends still need evidence of the path's rate or delay.
    input_startup: InputStartup,
    challenge: Option<Challenge>,
    /// A key exchange whose `KeyInit` had left was dropped for a changed challenge during this
    /// attempt: the server may hold a share this client no longer has.
    challenge_replaced: bool,
    /// The first key exchange of this attempt whose `KeyInit` left, kept when a later, different
    /// challenge replaced it: the server may have stored that share, and its `KeyReply` must
    /// still finish the handshake (ADR-7995).
    first_exchange: Option<(Challenge, Box<ClientHandshake>)>,
    /// A refresh-induced restart must not buy another timeout on its first challenge.
    preserve_challenge_deadline: bool,
    state: ClientState,
    token: u32,
    /// The resume ticket of the server's accept (all zeros: none).
    ticket: [u8; RESUME_TICKET_BYTES],
    /// The resumption credential of the server's accept (a sealed link's only).
    resumption: Option<ResumeCredential>,
    /// The one-round-trip resume of this attempt.
    resume: ResumeStage,
    keys: ClientKeys,
    server_key: Option<ServerKey>,
    unreliable_this_receive: u32,
    reliable_this_receive: u32,
    /// Bytes decompressed in the current `receive` ([`MAX_DECOMPRESSED_BYTES_PER_RECEIVE`]).
    decompressed_this_receive: usize,
    conn: Option<Connection>,
    /// The application's send limit on the link (ADR-16453), kept across connections so a
    /// reconnect sends under the same limit.
    pacing: Option<crate::connection::PeerPacing>,
    tick_rate_hz: u32,
    /// The server-tick estimate (spec 120 § 9.1, ADR-8077).
    clock: Option<ClockFilter>,
    /// The input lead steered from the server's feedback (§ 9.2).
    lead: LeadController,
    /// The server's last input feedback (§ 6.4).
    feedback: Option<LinkFeedback>,
    /// Newest tick [`NetClient::due_input_ticks`] handed out.
    last_due_tick: Option<u64>,
    /// The clock filter's epoch at the latest [`NetClient::due_input_ticks`] call: a re-anchor
    /// or step back since restarts the due ticks from the estimate (ADR-16146).
    due_epoch: u64,
    /// The ticks handed out on this connection (ADR-20133).
    delivered_ticks: DeliveredTicks,
    /// Ticks handed out that had been before.
    ticks_redelivered: u64,
    /// [`ClientEvent::InputsLate`] events so far.
    late_spells: u64,
    /// When the game last handed this client an input (`send_input`), for the idle check of
    /// the quality grade (ADR-10518).
    last_input_ms: Option<u64>,
    /// The current input frame follows a gap of at least two simulation ticks (ADR-17466).
    catchup_frame: bool,
    /// The wire 7 class the server's accept gave this client (N-27, ADR-11576).
    class: crate::handshake::ConnectionClass,
    /// Inputs [`NetClient::send_input`] held back because this client is a spectator.
    inputs_withheld: u64,
    /// Whether a spectator's input is held back ([`NetClient::set_spectator_input_withheld`]).
    withhold_spectator_input: bool,
    /// The loss-aware copy count of the last input send (ADR-8312).
    input_copies: u8,
    /// Input redundancy held to what the uplink carries (ADR-11022).
    uplink_trim: crate::tick::UplinkTrim,
    /// Input sends whose passive capacity reading alone would have trimmed the redundancy
    /// (ADR-16164).
    uplink_trims_unconfirmed: u64,
    /// The input send cadence of a thin uplink (ADR-11160 (1)).
    input_cadence: crate::tick::InputCadence,
    /// The tick of an input the cadence holds for the next send, and when it was handed over:
    /// a flush sends it once it has waited the interval (a game that stopped sending inputs).
    held_input: Option<(u64, u64)>,
    /// The input bundles in flight: `(essential message id, first tick, last tick)`, oldest
    /// first, at most [`MAX_BUNDLES_IN_FLIGHT`] (ADR-11160 (3)).
    sent_bundles: VecDeque<(u64, u64, u64)>,
    /// Most recent unsent essential input bundle `(id, first_tick, last_tick, at_ms)` so a
    /// catch-up burst within a stalled render frame replaces a strictly covered older bundle
    /// instead of emitting stale copies (ADR-17190).
    pending_input_bundle: Option<(u64, u64, u64, u64)>,
    /// When the I/O pump last sent a redundant copy of unacknowledged inputs during a frame stall.
    last_input_resend_ms: Option<u64>,
    /// Consecutive stall resends emitted since the last fresh `send_input`.
    stall_input_resends: u32,
    /// Total redundant input resends emitted by [`NetClient::pump_io`].
    input_resends_total: u64,
    /// Stale unsent input bundles replaced during catch-up bursts.
    catchup_inputs_coalesced: u64,
    /// The quality of the link to the server (ADR-8182).
    quality: QualityTracker,
    /// When the next clock stamp is due, and the queued one not packed yet.
    next_clock_ms: Option<u64>,
    pending_clock: Option<u64>,
    /// The server stamped a tick sync (ADR-8889): only then does this client send its own clock
    /// stamps, so a server without the clock lane never sees one.
    server_stamps: bool,
    /// This connection's server was told that compressed messages are welcome.
    pub(crate) compress_accepted: bool,
    /// The newest tick timeline a tick sync carried (ADR-14597); `None` until a server that
    /// skipped ticks sends one.
    tick_timeline: Option<u8>,
    /// The tick of the sync that moved this client onto `tick_timeline`. Server ticks
    /// never move backward, so a sync of an earlier tick is from before that timeline began.
    tick_timeline_from: u64,
    /// Tick syncs that moved the estimate to a new timeline at once.
    clock_reanchors: u64,
    /// Test hook: parse tick syncs as a client built before the timeline byte, which ignores
    /// the trailing byte.
    #[cfg(test)]
    pub(crate) legacy_tick_sync: bool,
    server_input_buffer_ticks: usize,
    last_heard_ms: u64,
    /// When this end's startup grace began (ADR-11739): the first send of this attempt's
    /// datagram that can admit the peer, so never later than the server's admission.
    joined_ms: u64,
    /// The first send, on this client's clock, of a datagram of this attempt that can admit it
    /// (a `ChallengeResponse`, a sealed join or a resume flight), cleared by a restart.
    join_sent_ms: Option<u64>,
    started: bool,
    interrupted: bool,
    inputs: InputHistory<G::Input>,
    conditioner: NetConditioner,
    events: VecDeque<ClientEvent<G>>,
    totals: EndpointTotals,
    now_ms: u64,
    /// Candidate server addresses waiting for path validation (ADR-8299, adversarial row 13).
    path: PathState,
    /// Trial opens per candidate server address per second.
    path_limiter: CandidateLimiter,
    /// The run-time content hash in this client's stamp ([`NetClient::set_content_hash`]).
    runtime_content: u64,
    /// The versions to announce instead of the game's ([`NetClient::set_version_stamp`]).
    stamp_override: Option<VersionStamp>,
    /// The version probe waiting for an answer.
    probe_wait: Option<ProbeWait>,
    /// The last `protocol_mismatch` refusal, resolved.
    version_mismatch: Option<VersionMismatchReport>,
    /// The replicated-schema hash sent in the version extension ([`NetClient::set_schema_hash`]).
    schema_hash: u64,
    /// The server's typed refusal (ADR-16185), once known.
    refusal: Option<RefusalReason>,
    /// Client capture (spec 120 § 15.5, ADR-8221): every receive, decrypted packet, input and
    /// flush goes here.
    capture: Option<CaptureTap>,
    /// Replay: the captured session this client reads instead of its socket.
    replay: Option<ReplayFeed>,
    /// Replay: the captured link was sealed (sets the packet header size).
    replay_sealed: bool,
    _game: PhantomData<fn() -> G>,
}

impl<G: NetGame, S: DatagramSocket> std::fmt::Debug for NetClient<G, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetClient")
            .field("game", &G::GAME_ID)
            .field("server", &self.server)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<G: NetGame, S: DatagramSocket> NetClient<G, S> {
    /// Starts connecting to `server` with `join` as the game's join data. Fails when the join
    /// data or a token field is too large for the handshake.
    pub fn connect(
        socket: S,
        server: SocketAddr,
        config: ClientConfig,
        join: &G::JoinData,
    ) -> Result<Self, WireError> {
        let join_data = Self::checked_join(&config, join)?;
        Ok(Self::unconnected(
            socket,
            server,
            config,
            join_data,
            fresh_nonce(),
        ))
    }

    fn checked_join(config: &ClientConfig, join: &G::JoinData) -> Result<Vec<u8>, WireError> {
        let join_data = join.to_bytes()?;
        if join_data.len() > MAX_JOIN_DATA_BYTES {
            return Err(WireError::TooLong {
                len: join_data.len(),
                max: MAX_JOIN_DATA_BYTES,
            });
        }
        // Validate the token fields now so a bad name fails here, not silently mid-handshake.
        ChallengeResponse {
            client_nonce: 0,
            cookie: [0; 16],
            token: JoinToken {
                name: config.name.clone(),
                role: config.role,
                build: config.build.clone(),
                password_proof: [0; 32],
                join_data: join_data.clone(),
                resume: config.resume,
            },
        }
        .to_datagram()?;
        Ok(join_data)
    }

    /// A client before its first receive: nothing sent, nothing heard.
    fn unconnected(
        socket: S,
        server: SocketAddr,
        config: ClientConfig,
        join_data: Vec<u8>,
        client_nonce: u64,
    ) -> Self {
        Self {
            socket,
            server,
            inputs: InputHistory::new(config.input_redundancy),
            conditioner: NetConditioner::new(config.conditioner.clone()),
            class: crate::handshake::ConnectionClass::for_role(config.role),
            config,
            join_data,
            client_nonce,
            started_ms: None,
            last_poll_ms: None,
            attempt_sent_ms: None,
            key_init_sent_ms: None,
            restarts: 0,
            last_handshake_ms: None,
            prev_poll_ms: None,
            server_timeout: PeerTimeout::Default,
            flight_sent_ms: None,
            handshake_rtt_ms: None,
            handshake_one_way_ms: 0.0,
            input_startup: InputStartup::Waiting,
            presentation_capable: false,
            presentation_offer: None,
            presented_levels: [None; 2],
            challenge: None,
            challenge_replaced: false,
            first_exchange: None,
            preserve_challenge_deadline: false,
            state: ClientState::Connecting,
            token: 0,
            ticket: [0; RESUME_TICKET_BYTES],
            resumption: None,
            resume: ResumeStage::Idle,
            keys: ClientKeys::Plain,
            server_key: None,
            unreliable_this_receive: 0,
            reliable_this_receive: 0,
            decompressed_this_receive: 0,
            conn: None,
            pacing: None,
            tick_rate_hz: 0,
            clock: None,
            lead: LeadController::default(),
            feedback: None,
            last_due_tick: None,
            due_epoch: 0,
            delivered_ticks: DeliveredTicks::default(),
            ticks_redelivered: 0,
            late_spells: 0,
            last_input_ms: None,
            catchup_frame: false,
            inputs_withheld: 0,
            withhold_spectator_input: true,
            input_copies: 0,
            uplink_trim: crate::tick::UplinkTrim::default(),
            uplink_trims_unconfirmed: 0,
            input_cadence: crate::tick::InputCadence::default(),
            held_input: None,
            sent_bundles: VecDeque::new(),
            pending_input_bundle: None,
            last_input_resend_ms: None,
            stall_input_resends: 0,
            input_resends_total: 0,
            catchup_inputs_coalesced: 0,
            quality: QualityTracker::default(),
            next_clock_ms: None,
            pending_clock: None,
            server_stamps: false,
            compress_accepted: false,
            tick_timeline: None,
            tick_timeline_from: 0,
            clock_reanchors: 0,
            #[cfg(test)]
            legacy_tick_sync: false,
            server_input_buffer_ticks: 64,
            last_heard_ms: 0,
            joined_ms: 0,
            join_sent_ms: None,
            started: false,
            interrupted: false,
            events: VecDeque::new(),
            totals: EndpointTotals::default(),
            now_ms: 0,
            path: PathState::default(),
            path_limiter: CandidateLimiter::new(crate::server::REBIND_ATTEMPTS_PER_S, fresh_secret()),
            runtime_content: 0,
            stamp_override: None,
            probe_wait: None,
            version_mismatch: None,
            schema_hash: 0,
            refusal: None,
            capture: None,
            replay: None,
            replay_sealed: false,
            _game: PhantomData,
        }
    }

    /// Declares a content hash known only at run time in this client's version stamp (ADR-7985);
    /// a server that requires one ([`crate::server::NetServer::set_content_hash`]) refuses another.
    /// Call it before the first [`NetClient::flush`] sends the connect request.
    pub fn set_content_hash(&mut self, content_hash: u64) {
        self.runtime_content = content_hash;
    }

    /// Replaces the versions this client announces in its connect request (a session client
    /// announces its manifest's game version). The protocol id is not changed. Call it before the
    /// first [`NetClient::flush`].
    pub fn set_version_stamp(&mut self, stamp: VersionStamp) {
        self.stamp_override = Some(stamp);
    }

    /// The versions this client sends in its connect request (spec 120 § 12.2).
    pub fn version_stamp(&self) -> VersionStamp {
        self.stamp_override
            .clone()
            .unwrap_or_else(|| VersionStamp::of_with::<G>(self.runtime_content))
    }

    /// The last `protocol_mismatch` refusal and which side is older, once known.
    pub fn version_mismatch(&self) -> Option<&VersionMismatchReport> {
        self.version_mismatch.as_ref()
    }

    /// Declares the replicated-schema hash in this client's version extension (ADR-16185; a
    /// `NetLink` app's `regia_net::runtime::protocol_hash`); a server that requires one
    /// ([`crate::server::NetServer::set_schema_hash`]) refuses another with `schema_mismatch`.
    /// Call it before the first [`NetClient::flush`].
    pub fn set_schema_hash(&mut self, schema_hash: u64) {
        self.schema_hash = schema_hash;
    }

    /// The version extension this client sends: its schema hash and its build id's hash.
    pub fn version_extension(&self) -> VersionExtension {
        VersionExtension::new(self.schema_hash, &self.config.build)
    }

    /// Why the server refused this client, typed so the game can show "update your game"
    /// (ADR-16185): the reason the server sent, or one read from the deny (`build_mismatch`) or
    /// from the versions (`protocol_mismatch` from a server that sends no reason). `None` until a
    /// version or build refusal arrives.
    pub fn refusal(&self) -> Option<RefusalReason> {
        self.refusal
    }

    /// True while a version probe waits for the server's answer.
    pub fn probe_pending(&self) -> bool {
        self.probe_wait.is_some()
    }

    /// A client that replays a captured session (spec 120 § 15.5, ADR-8221;
    /// [`crate::capture`]): each [`NetClient::receive`] takes the records of the next captured
    /// receive instead of reading `socket`, so the same decrypted packets reach the connection at
    /// the same milliseconds. It sends nothing (the datagrams are counted and dropped), runs no
    /// handshake (the captured accept connects it) and no connect timeout (a captured end while
    /// connecting ends it). Call it with the times the capture's receive and flush records give,
    /// and attach a [`CaptureTap`] to compare its records with [`crate::capture::compare_sessions`].
    ///
    /// # Errors
    ///
    /// `capture_protocol_mismatch` when the session was captured by another game or protocol.
    pub fn replay(socket: S, config: ClientConfig, feed: ReplayFeed) -> Result<Self, CaptureError> {
        let mine = (G::GAME_ID, protocol_id::<G>());
        match feed.protocol() {
            Some(theirs) if theirs == mine => {}
            other => {
                return Err(CaptureError::ProtocolMismatch {
                    captured: other.map_or_else(|| "nothing".to_owned(), |(g, p)| format!("{g} {p:#018x}")),
                    replaying: format!("{} {:#018x}", mine.0, mine.1),
                });
            }
        }
        let mut c = Self::unconnected(socket, SocketAddr::from(([0, 0, 0, 0], 0)), config, Vec::new(), 0);
        let mut feed = feed;
        feed.records.pop_front(); // The session record.
        c.replay = Some(feed);
        Ok(c)
    }

    /// Attaches a client capture (ADR-8221), or detaches it with `None`. Attaching writes a
    /// session record: attach it before the first [`NetClient::receive`] to capture the whole
    /// connection.
    pub fn set_capture(&mut self, tap: Option<CaptureTap>) {
        if let Some(t) = &tap {
            t.push(CaptureRecord::Session {
                game: G::GAME_ID.to_owned(),
                protocol: protocol_id::<G>(),
            });
        }
        self.capture = tap;
    }

    /// The attached capture.
    pub fn capture(&self) -> Option<&CaptureTap> {
        self.capture.as_ref()
    }

    /// The replay feed of a client made by [`NetClient::replay`].
    pub fn replay_feed(&self) -> Option<&ReplayFeed> {
        self.replay.as_ref()
    }

    fn record(&self, r: impl FnOnce() -> CaptureRecord) {
        if let Some(t) = &self.capture {
            t.push(r());
        }
    }

    /// Current state.
    pub fn state(&self) -> &ClientState {
        &self.state
    }

    /// Our peer id once connected.
    pub fn peer_id(&self) -> Option<PeerId> {
        match self.state {
            ClientState::Connected { peer } => Some(peer),
            _ => None,
        }
    }

    /// True while connected.
    pub fn is_connected(&self) -> bool {
        matches!(self.state, ClientState::Connected { .. })
    }

    /// Overrides this client's silence timeout toward the server, and the interruption threshold
    /// that follows from it ([`PeerTimeout::apply`] on the configured thresholds, ADR-16453).
    /// [`PeerTimeout::Never`] is meant for the in-process player of a listen server only: its
    /// link then ends on the server's goodbye or kick, [`Self::disconnect`] or a protocol failure,
    /// never on silence or on a long gap between this client's own polls. Applies from the next
    /// [`Self::receive`] and lasts for this client's life.
    pub fn set_server_timeout(&mut self, timeout: PeerTimeout) {
        self.server_timeout = timeout;
    }

    /// The silence override toward the server ([`Self::set_server_timeout`]).
    #[must_use]
    pub fn server_timeout(&self) -> PeerTimeout {
        self.server_timeout
    }

    /// The policy that judges the server's silence under the override; `None` when silence never
    /// ends the link. The override is applied to the configured thresholds before sanitizing, so
    /// an explicit `timeout_ms` keeps the configured interruption threshold when it still fits.
    fn silence_policy(&self) -> Option<crate::session::TimeoutPolicy> {
        self.server_timeout.apply(crate::session::TimeoutPolicy {
            timeout_ms: self.config.timeout_ms,
            interrupt_ms: self.config.interrupt_ms,
            start_grace_ms: self.config.start_grace_ms,
        })
    }

    /// Limits what this client sends to the server to `pacing` (ADR-16453): a token bucket of
    /// `burst_bytes` refilled at `bytes_per_second`, counted in packet body bytes, applied with
    /// the rate controller on or off (the tighter of the two paces the link). `None` clears it.
    /// The limit is kept across reconnects and takes effect at once on a live connection.
    pub fn set_peer_pacing(&mut self, pacing: Option<crate::connection::PeerPacing>) {
        self.pacing = pacing;
        if let Some(conn) = self.conn.as_mut() {
            conn.set_peer_pacing(pacing);
        }
    }

    /// The send limit set by [`NetClient::set_peer_pacing`] (`None` when there is none).
    #[must_use]
    pub fn peer_pacing(&self) -> Option<crate::connection::PeerPacing> {
        self.pacing
    }

    /// The server's tick rate (0 before the accept).
    pub fn tick_rate_hz(&self) -> u32 {
        self.tick_rate_hz
    }

    /// The roster selected this spare connection. Time spent speculating cannot
    /// count against the actual attempt, even if no challenge ever arrived.
    pub(crate) fn begin_handoff_attempt(&mut self, join: &G::JoinData) -> Result<(), WireError> {
        // The spare has sent no join. Freeze the game report only at actual loss.
        self.join_data = Self::checked_join(&self.config, join)?;
        self.started_ms = None;
        self.last_handshake_ms = None;
        Ok(())
    }

    /// True when the link is sealed.
    pub fn is_sealed(&self) -> bool {
        matches!(self.keys, ClientKeys::Sealed(_))
    }

    /// The Noise handshake hash of the sealed link (channel binding: the server's side of this
    /// link holds the same bytes); `None` before the link is sealed or on a plain link.
    pub fn handshake_hash(&self) -> Option<[u8; 32]> {
        match &self.keys {
            ClientKeys::Sealed(link) => Some(*link.handshake_hash()),
            _ => None,
        }
    }

    /// The key the server proved, once it did.
    pub fn server_key(&self) -> Option<ServerKey> {
        self.server_key
    }

    /// Replaces the request nonce this client drew, before its first update sends the
    /// `ConnectRequest`. For deterministic tests and fuzz targets only (ADR-3283): a real client
    /// keeps its random nonce, so a reply recorded from another attempt is dropped at the nonce
    /// check.
    pub fn with_request_nonce(mut self, nonce: u64) -> Self {
        self.client_nonce = nonce;
        self
    }

    /// True when this client refuses a plain link.
    fn crypto_required(&self) -> bool {
        self.config.server_key.is_some() || self.config.crypto.requires(self.server)
    }

    fn header_bytes(&self) -> usize {
        if self.is_sealed() || self.replay_sealed {
            SEALED_RESERVED_HEADER_BYTES
        } else {
            CONNECTED_HEADER_BYTES
        }
    }

    /// Next queued event.
    pub fn poll_event(&mut self) -> Option<ClientEvent<G>> {
        self.events.pop_front()
    }

    /// The resume ticket the server's accept carried (spec 120 § 10.3): pass it as
    /// [`ClientConfig::resume`] on the next connection to come back as the same peer. `None`
    /// before the accept, or when the server keeps no dormant peers.
    pub fn resume_ticket(&self) -> Option<[u8; RESUME_TICKET_BYTES]> {
        (self.ticket != [0; RESUME_TICKET_BYTES]).then_some(self.ticket)
    }

    /// The resumption credential of the server's accept (wire 6, ADR-8858): pass it as
    /// [`ClientConfig::resumption`] on the next connection, with [`NetClient::resume_ticket`] as
    /// [`ClientConfig::resume`], to come back as the same peer in one round trip. `None` before
    /// the accept, on a plain link, or when the server keeps no dormant peers.
    pub fn resumption(&self) -> Option<ResumeCredential> {
        self.resumption.clone()
    }

    /// True while connected and the server has been silent past the interruption interval
    /// (between [`ClientEvent::PeerInterrupted`] and [`ClientEvent::PeerRestored`]).
    pub fn is_interrupted(&self) -> bool {
        self.is_connected() && self.interrupted
    }

    /// Gives the socket back (the connection state is dropped, no goodbye is sent): a reconnect
    /// over a caller-owned socket (a Steam socket, a QUIC endpoint) starts its next handshake on
    /// the same transport (spec 120 § 10.3, ADR-8352).
    pub fn into_socket(self) -> S {
        self.socket
    }

    /// Endpoint counters.
    pub fn totals(&self) -> EndpointTotals {
        self.totals
    }

    /// The wire 7 class the server's accept gave this client (N-27, ADR-11576): a player, or a
    /// spectator and the delay its feed runs at. Before the accept, the class of the configured
    /// role with no delay.
    pub fn class(&self) -> crate::handshake::ConnectionClass {
        self.class
    }

    /// Inputs [`Self::send_input`] held back because this client is a spectator (N-27,
    /// ADR-11576).
    pub fn inputs_withheld(&self) -> u64 {
        self.inputs_withheld
    }

    /// Whether [`Self::send_input`] holds a spectator's input back: on from the start (N-27,
    /// ADR-11576). Off, a spectator's input is sent the way a client of another build, or a
    /// modified one, sends it, and the server refuses, scores and names it (`spectator_input`,
    /// ADR-7984); the tests of that defense turn it off. A game leaves it on.
    pub fn set_spectator_input_withheld(&mut self, withhold: bool) {
        self.withhold_spectator_input = withhold;
    }

    /// Replaces the outbound conditioner configuration.
    pub fn set_conditioner(&mut self, config: ConditionerConfig) {
        self.conditioner.set_config(config);
    }

    /// The conditioner.
    pub fn conditioner(&self) -> &NetConditioner {
        &self.conditioner
    }

    /// Shortest round-trip time measured during the transport connect handshake (ADR-10096), in
    /// milliseconds, once the server has accepted. Used to seed client prediction's initial RTT
    /// so clients joining mid-match start predicting on the first server state instead of
    /// stalling for an extra post-connect round trip (ADR-17231).
    #[must_use]
    pub fn handshake_rtt_ms(&self) -> Option<u64> {
        self.handshake_rtt_ms
    }

    /// Estimated server tick at `now_ms`: the tick the server will be on when a packet sent now
    /// arrives, from an NTP-style filter over the last eight tick syncs (spec 120 § 9.1,
    /// ADR-8077): the least delayed sync sets the offset, plus half the round-trip time bounded to
    /// the server input horizon with room for two lead ticks. It slews by at most 5 % toward a
    /// new offset and steps forward only over 8 ticks ([`NetClient::clock_resyncs`]). When
    /// consecutive tick syncs show the server ticking slower than nominal (below
    /// [`crate::feedback::CLOCK_RATE_SLOW_THRESHOLD`], e.g. a CPU-starved listen host; ADR-16869),
    /// the filter tracks the server's observed tick rate ([`NetClient::clock_rate`]), holds at
    /// `0x` without stepping backward while the server is behind ([`NetClient::clock_rate_state`]),
    /// and recovers smoothly to `1.0x` once nominal ticks return. It moves backward only after the
    /// server's tick syncs fell silent and the server came back steady more than 8 ticks behind it
    /// (a server that stopped ticking for a while): then it steps back to the server once
    /// ([`NetClient::clock_steps_back`]). Stamp inputs [`NetClient::input_lead_ticks`] ahead of
    /// it, or use [`NetClient::due_input_ticks`].
    ///
    /// On a symmetric path this is the tick the server is on now: the way to the server is the
    /// lead's to cover, and the server's feedback sets it. Right after the accept, before the
    /// connection has a round-trip sample of its own, the round trip is the handshake's
    /// (ADR-10096), so the estimate is on the server's tick from the first frame on any path.
    pub fn estimated_server_tick(&self, now_ms: u64) -> u64 {
        self.clock.as_ref().map_or(0, |c| c.tick(now_ms))
    }

    /// Restarts the tick estimate after a multiplayer pause (spec 124 § 7.5 item 3, ADR-11890
    /// item 9): the server steps `resume_tick` (the agreed tick plus one) at local `now_ms`, the
    /// resume instant of the countdown. A new epoch: the tick samples go, the round trip stays,
    /// and it is not counted in [`NetClient::clock_resyncs`]. Does nothing before the first sync.
    pub fn reanchor_clock(&mut self, resume_tick: u64, now_ms: u64) {
        if let Some(clock) = self.clock.as_mut() {
            clock.reanchor(resume_tick, now_ms);
        }
    }

    /// Tick syncs that re-anchored the tick estimate because the server skipped ticks
    /// (`NetServer::skip_ticks`, ADR-14597). Not counted in [`NetClient::clock_resyncs`].
    pub fn clock_reanchors(&self) -> u64 {
        self.clock_reanchors
    }

    /// One tick sync of `tick` on `timeline` (`None` for a sync without one), arrived at `now`.
    ///
    /// A sync on a newer timeline than the last one seen re-anchors the estimate at once (in
    /// either direction) instead of slewing: the server skipped ticks. A sync on an older timeline,
    /// or without one after one was seen, describes the server before the skip, a reordered or
    /// delayed copy, and is dropped. On one timeline the filter takes the sync as before.
    ///
    /// The one-byte timeline wraps, so its difference alone cannot order two timelines 128 or
    /// more skips apart (a client that heard no sync across that many). The tick settles it: a
    /// different timeline whose tick is past the one that began the current timeline is newer,
    /// and one whose tick is before it is older.
    #[cfg(test)]
    pub(crate) fn on_tick_sync(&mut self, tick: u64, timeline: Option<u8>, now: u64) {
        self.on_tick_sync_with_stamp(tick, timeline, None, now);
    }

    pub(crate) fn on_tick_sync_with_stamp(
        &mut self,
        tick: u64,
        timeline: Option<u8>,
        sent_ms: Option<u32>,
        now: u64,
    ) {
        let newer = match (timeline, self.tick_timeline) {
            (None, None) => false,
            (Some(_), None) => true,
            (None, Some(_)) => return,
            (Some(t), Some(seen)) => match t.wrapping_sub(seen) {
                0 => false,
                _ if tick < self.tick_timeline_from => return,
                1..=127 => true,
                _ if tick > self.tick_timeline_from => true,
                _ => return,
            },
        };
        // Never far ahead of the clock: one forged sync of `u64::MAX` would freeze the estimate,
        // and the server would drop every later input as far-future. A skip may lead further on
        // a sealed link, where only the server can send a sync. A reordered (older) sync is only a
        // more delayed sample, which the filter passes over; on one timeline the estimate moves
        // backward only after a silence of the syncs (`ClockFilter`).
        let guarded = !(newer && self.is_sealed());
        if guarded && sync_too_far(tick, self.estimated_server_tick(now), self.tick_rate_hz) {
            self.totals.malformed += 1;
            return;
        }
        if newer {
            self.tick_timeline = timeline;
            self.tick_timeline_from = tick;
            if self.clock.is_some() {
                self.clock_reanchors += 1;
            }
            self.reanchor_clock(tick, now);
        }
        let one_way = self.clock_one_way_ms();
        // The larger of the smoothed and the latest round trip: a queue that builds up raises
        // the latest sample at once, the smoothed one only over several round trips.
        let path_one_way = self
            .conn
            .as_ref()
            .and_then(Connection::round_trip_ms)
            .map(|ms| ms / 2.0)
            .filter(|ms| *ms > 0.0);
        let poll_gap_ms = self.prev_poll_ms.map_or(0, |prev| now.saturating_sub(prev));
        if let Some(clock) = self.clock.as_mut() {
            if let Some(ms) = path_one_way {
                clock.set_path_one_way(ms);
            }
            clock.on_sync_with_stamp(tick, now, one_way, poll_gap_ms, sent_ms);
        }
    }

    /// Times the tick estimate stepped forward over 8 ticks instead of slewing (a resync, spec
    /// 120 § 9.1). The first eight syncs after connecting anchor the clock and are not counted.
    pub fn clock_resyncs(&self) -> u64 {
        self.clock.as_ref().map_or(0, ClockFilter::resyncs)
    }

    /// Times the tick estimate stepped back to the server's tick instead of slewing (spec 120
    /// § 9.1): the server's tick syncs fell silent while the client was polling for longer than
    /// their usual spacing plus 8 ticks, and on the third steady sync after the silence
    /// ([`crate::feedback::CLOCK_BACK_CONFIRM_SYNCS`], judged on the post-silence syncs alone)
    /// the server was more than 8 ticks behind the estimate (it stopped ticking and carried on
    /// from the tick it stopped at). Slewing back at 5 % took twenty times the silence. Syncs
    /// queued while the client was not polling coalesce in one poll and do not trigger a backward
    /// step (ADR-15913). After a step back, [`NetClient::due_input_ticks`] restarts at the new
    /// target (ADR-16146).
    pub fn clock_steps_back(&self) -> u64 {
        self.clock.as_ref().map_or(0, ClockFilter::steps_back)
    }

    /// Observed server tick progression rate relative to nominal (`1.0` nominal, down to `0.0`
    /// stalled; ADR-16869). Returns `1.0` before the clock filter is anchored.
    pub fn clock_rate(&self) -> f64 {
        self.clock.as_ref().map_or(1.0, ClockFilter::observed_rate)
    }

    /// Rate-tracking state of the server-tick estimate at `now_ms`: `Nominal`, `Slowed`, or
    /// `Holding` (advancing at `0x` while a starved server catches up; ADR-16869).
    pub fn clock_rate_state(&self, now_ms: u64) -> ClockRateState {
        self.clock
            .as_ref()
            .map_or(ClockRateState::Nominal, |c| c.rate_state(now_ms))
    }

    /// Input sends whose uplink capacity reading came from passive packet-pair samples alone,
    /// put the send over the uplink's share and found no standing queue behind it, so the reading
    /// did not trim the input redundancy (ADR-16164). Per-packet jitter spreads a pair that met no
    /// bottleneck, so such a reading alone does not show one; a packet train's narrow-path rate,
    /// or a queue delay of at least 25 ms, still trims. A count that grows on a link with random
    /// loss and no bottleneck is the expected reading; the trim's queue-and-loss rule still
    /// applies to every send.
    pub fn uplink_trims_unconfirmed(&self) -> u64 {
        self.uplink_trims_unconfirmed
    }

    /// Ticks ahead of [`NetClient::estimated_server_tick`] to stamp inputs (spec 120 § 9.2,
    /// ADR-8077). Steered from the server's [`LinkFeedback`]: it aims for a 5th percentile
    /// arrival margin of at least one tick, rises at once by the deficit, falls by one tick
    /// after five calm seconds and stays inside the server's input buffer. Before the first
    /// feedback it is two ticks, two measured jitters and the path's one-way delay as the
    /// handshake measured it (half its shortest round trip less the server's tick, ADR-10096),
    /// so the first inputs of a slow path are stamped for ticks they can still reach and a LAN
    /// starts at two ticks.
    pub fn input_lead_ticks(&self) -> u64 {
        let max = self.max_input_lead();
        u64::from(
            self.lead
                .lead()
                .unwrap_or_else(|| self.initial_input_lead())
                .clamp(1, max),
        )
    }

    /// Ticks to sample and send inputs for now: every tick after the last one this returned, up
    /// to `estimated_server_tick(now_ms) + input_lead_ticks()`, so a raised lead or a clock step
    /// leaves no gap and no tick is stamped twice. Empty when no new tick is due (the server
    /// clock has not moved a tick or the lead dropped: the ticks up to the last one returned were
    /// sent already and are not stamped again). After the estimate re-anchored or stepped back to
    /// or before a tick already returned (a server that came back from a stall,
    /// [`NetClient::clock_reanchors`], [`NetClient::clock_steps_back`]), the ticks restart at the
    /// new target and are stamped again with fresh inputs, so the inputs resume at once instead
    /// of after the estimate climbed back past the ticks stamped before the jump (ADR-16146).
    /// With [`ClientConfig::restamp_after_clock_step`] off they do not restart: no tick is due
    /// until the target passes the last one returned.
    /// [`NetClient::due_ticks`] returns the same ticks and marks the repeats.
    /// Call once per frame and [`NetClient::send_input`] each tick:
    /// `for tick in client.due_input_ticks(now_ms) { client.send_input(tick, sample())?; }`.
    pub fn due_input_ticks(&mut self, now_ms: u64) -> std::ops::Range<u64> {
        if !self.is_connected() {
            return 0..0;
        }
        let lead = self.input_lead_ticks();
        // The estimate follows the server's word, so it can stand at the last tick there is.
        let mut target = self.estimated_server_tick(now_ms).saturating_add(lead);
        if let Some(clock) = self.clock.as_ref()
            && clock.rate_slowed()
            && let Some(newest_sync) = clock.newest_sync_tick()
        {
            // While the server is ticking slower than nominal, never stamp ticks past the bounded
            // lead above the newest confirmed server tick (ADR-16869).
            let scaled_one_way = (clock.observed_rate() * clock.last_one_way_ms() / self.tick_ms())
                .ceil()
                .max(0.0) as u64;
            let max_lead = u64::from(self.max_input_lead());
            let bounded_lead = (lead + 2 * crate::feedback::CLOCK_STEP_TICKS).min(max_lead);
            let horizon = newest_sync
                .saturating_add(scaled_one_way)
                .saturating_add(bounded_lead);
            target = target.min(horizon);
        }
        // The range below ends one past the target.
        let target = target.min(u64::MAX - 1);
        let epoch = self.clock.as_ref().map_or(0, ClockFilter::epoch);
        if epoch != self.due_epoch {
            self.due_epoch = epoch;
            // A jump back to or before the ticks already stamped restarts them at the new
            // target. The record of those ticks goes with them (remembered, arrived, held or in
            // flight), so each is sampled and sent again as a fresh input: the server keeps the
            // first input of a tick it still holds and takes the new one for a tick it dropped
            // as too far ahead. With the restart off the range below stays empty until the target
            // passes the last tick returned.
            if self.config.restamp_after_clock_step && self.last_due_tick.is_some_and(|last| last >= target) {
                self.inputs.forget_from(target);
                self.sent_bundles.retain(|b| b.2 < target);
                if self.held_input.is_some_and(|(held, _)| held >= target) {
                    self.held_input = None;
                }
                self.last_due_tick = Some(target.saturating_sub(1));
            }
        }
        let from = self.last_due_tick.map_or(target, |t| t.saturating_add(1));
        if from <= target {
            self.last_due_tick = Some(target);
        }
        let ticks = from..(target + 1).max(from);
        self.ticks_redelivered += self.delivered_ticks.insert(&ticks);
        ticks
    }

    /// The ticks of [`NetClient::due_input_ticks`], each with whether this connection handed it
    /// to the game before (ADR-20133), by either call. Send an input for every tick, and do what
    /// belongs to a tick once (a local step, a one-shot action) only when it is not a repeat:
    ///
    /// ```
    /// # fn frame<G: regia_net::NetGame, S: regia_net::DatagramSocket>(
    /// #     client: &mut regia_net::NetClient<G, S>,
    /// #     now_ms: u64,
    /// #     step_local: impl Fn(u64),
    /// #     sample: impl Fn() -> G::Input,
    /// # ) -> Result<(), regia_net::SendError> {
    /// for due in client.due_ticks(now_ms) {
    ///     if !due.redelivered {
    ///         step_local(due.tick);
    ///     }
    ///     client.send_input(due.tick, sample())?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Call this or `due_input_ticks` once per frame, not both: each hands out the ticks due.
    pub fn due_ticks(&mut self, now_ms: u64) -> DueTicks {
        let before = self.delivered_ticks;
        DueTicks::new(self.due_input_ticks(now_ms), before)
    }

    /// Ticks handed out a second time on this connection because the clock stepped back
    /// ([`redelivered`](crate::DueTick::redelivered)). Always 0 with
    /// [`ClientConfig::restamp_after_clock_step`] off.
    pub fn ticks_redelivered(&self) -> u64 {
        self.ticks_redelivered
    }

    /// The server's last input feedback (spec 120 § 6.4): arrival margins, late, missing and
    /// too-far-ahead counts, upstream loss. `None` before the first.
    pub fn link_feedback(&self) -> Option<&LinkFeedback> {
        self.feedback.as_ref()
    }

    /// This client's input timing for `net.status` (ADR-8077); `None` before connecting.
    pub fn input_timing(&self) -> Option<InputTiming> {
        self.is_connected().then(|| InputTiming {
            lead_ticks: u32::try_from(self.input_lead_ticks()).unwrap_or(u32::MAX),
            clock_resyncs: self.clock_resyncs(),
            late_spells: self.late_spells,
            feedback: self.feedback,
            unacked_inputs: u32::try_from(self.inputs.len()).unwrap_or(u32::MAX),
            input_copies: self.input_copies,
            input_send_interval: self.input_cadence.interval,
            clock_reanchors: self.clock_reanchors,
            ticks_redelivered: self.ticks_redelivered,
        })
    }

    fn tick_ms(&self) -> f64 {
        1000.0 / f64::from(self.tick_rate_hz.max(1))
    }

    /// The largest input lead: two ticks inside the server's input buffer.
    fn max_input_lead(&self) -> u32 {
        u32::try_from(self.server_input_buffer_ticks.saturating_sub(2).max(1)).unwrap_or(u32::MAX)
    }

    /// The lead before the server's first feedback: two ticks and two jitters for the spread of
    /// the arrivals, and the way to the server (the estimate is the server's tick now; an input
    /// sent now arrives a one-way delay later; ADR-10096). Without the way every input of a
    /// path longer than the two ticks was late until the first feedback had come back and
    /// raised the lead, a round trip and a one-way delay after the connect.
    fn initial_input_lead(&self) -> u32 {
        let jitter_ms = self.conn.as_ref().map_or(0.0, |c| c.stats().jitter_ms);
        2 + ((2.0 * jitter_ms + self.lead_way_ms()) / self.tick_ms())
            .ceil()
            .clamp(0.0, 1024.0) as u32
    }

    /// The path's one-way delay for the startup lead: the handshake's (ADR-10096), which has the
    /// server's wait for its tick taken off already (the lead's two ticks hold that wait, so a
    /// LAN starts at two ticks as before). It is not taken from the connection's round trip:
    /// that one grows with every queue the first seconds build (the rate control finding a
    /// bottleneck), which is the server's feedback to answer. A startup lead that followed it
    /// kept `congested` over its bottleneck past the fifth second in 10 of 64 seeds. Bounded like
    /// the clock's.
    fn lead_way_ms(&self) -> f64 {
        let max_ticks = self.server_input_buffer_ticks.saturating_sub(3) as f64;
        self.handshake_one_way_ms.min(max_ticks * self.tick_ms())
    }

    /// Upper bound on the propagation round trip from the handshake, including a server tick.
    fn handshake_round_trip_bound_ms(&self) -> Option<f64> {
        (self.handshake_one_way_ms > 0.0).then(|| 2.0 * self.handshake_one_way_ms + self.tick_ms())
    }

    /// One-way delay for the clock filter: half the round-trip time (the handshake's, until
    /// the connection has measured one, ADR-10096), bounded so the estimate leaves the input lead
    /// two ticks inside the server horizon. A standing queue (25 ms or more) that this client's
    /// own packets meet on the way out comes off the round trip first, down to the minimum round
    /// trip (ADR-11160 (5)): the tick syncs come the other way. A thin client's uplink queue (its connect, its command
    /// bursts) otherwise ran the estimate ahead by half of it (up to a second on a 2 s queue),
    /// and the estimate came back at 5 % of the clock.
    fn clock_one_way_ms(&self) -> f64 {
        let rtt = self.conn.as_ref().map(|c| {
            let stats = c.stats();
            let out_queue = c.out_queue_ms();
            if out_queue >= crate::cc::QUEUE_DELAY_THRESHOLD_MS {
                // At the connect the minimum round trip may itself have waited in the queue:
                // the handshake's round trip bounds it (ADR-11505).
                let floor = self
                    .handshake_round_trip_bound_ms()
                    .map_or(stats.min_rtt_ms, |bound| stats.min_rtt_ms.min(bound));
                (stats.rtt_ms - out_queue).max(floor)
            } else {
                stats.rtt_ms
            }
        });
        let one_way = match rtt {
            Some(rtt) if rtt > 0.0 => rtt / 2.0,
            _ => self.handshake_one_way_ms,
        };
        let max_ticks = self.server_input_buffer_ticks.saturating_sub(3) as f64;
        one_way.min(max_ticks * self.tick_ms())
    }

    /// Matches a custom server input horizon for the clock estimate's RTT clamp and the input
    /// lead's clamp until the server's first [`LinkFeedback`] says the real value. The default
    /// matches the server's 64 ticks.
    pub fn set_server_input_buffer_ticks(&mut self, ticks: usize) {
        self.server_input_buffer_ticks = ticks.max(1);
    }

    // The essential class (inputs ride inside the rate controller's floor): the ECS bridge and
    // session adapter (ADR-8032) and lockstep seat inputs (ADR-8487).
    pub(crate) fn send_essential_message(&mut self, message: &G::Message) -> Result<(), SendError> {
        let header_bytes = self.header_bytes();
        let conn = self.conn.as_mut().ok_or(SendError::NotConnected)?;
        let mut w = WireWriter::new();
        w.u8(LANE_GAME);
        message.encode(&mut w);
        conn.send_essential(
            w.finish_checked().map_err(|error| {
                self.totals.encode_errors += 1;
                SendError::Encode(error)
            })?,
            header_bytes,
        )?;
        self.note_started_sending();
        Ok(())
    }

    /// Queues an essential unreliable message, cancelling any previous unsent message recorded in
    /// `slot` so repeated ACKs or stall resends between flushes never pile up duplicates
    /// (ADR-17190).
    #[cfg(feature = "ecs")]
    pub(crate) fn send_essential_message_replacing(
        &mut self,
        slot: &mut Option<u64>,
        message: &G::Message,
    ) -> Result<(), SendError> {
        let header_bytes = self.header_bytes();
        let conn = self.conn.as_mut().ok_or(SendError::NotConnected)?;
        let mut w = WireWriter::new();
        w.u8(LANE_GAME);
        message.encode(&mut w);
        let bytes = w.finish_checked().map_err(|error| {
            self.totals.encode_errors += 1;
            SendError::Encode(error)
        })?;
        if let Some(prev) = slot.take() {
            conn.cancel_essential(prev);
        }
        let id = conn.queue_unreliable(bytes, header_bytes, true)?;
        *slot = Some(id);
        self.note_started_sending();
        Ok(())
    }

    /// Queues a game message.
    pub fn send(&mut self, channel: Channel, message: &G::Message) -> Result<(), SendError> {
        let header_bytes = self.header_bytes();
        let conn = self.conn.as_mut().ok_or(SendError::NotConnected)?;
        let mut w = WireWriter::new();
        w.u8(LANE_GAME);
        message.encode(&mut w);
        conn.send(
            channel,
            w.finish_checked().map_err(|error| {
                self.totals.encode_errors += 1;
                SendError::Encode(error)
            })?,
            header_bytes,
        )?;
        self.note_started_sending();
        Ok(())
    }

    /// Game data or an input left for the server, whose arrival ends the server's startup grace
    /// for this peer: this end's grace ends with it (ADR-11739). Startup is
    /// directional, so a client that sends before it receives would otherwise keep a grace the
    /// server no longer gives, and a stale backlog could revive a link the server forgot. A
    /// datagram that never arrives only makes this end the stricter one. `NetSession` sets the
    /// flag from its lifecycle on every receive, as it does on the server.
    fn note_started_sending(&mut self) {
        self.started = true;
    }

    /// Records the input for `tick` and queues a bundle of the recent inputs on the unreliable
    /// channel. Stamp inputs a little ahead of [`NetClient::estimated_server_tick`] so they arrive
    /// before the server simulates that tick.
    ///
    /// Size-aware (ADR-7896): the bundle holds the newest consecutive inputs that fit one
    /// datagram ([`NetClient::input_bundle_budget`]), always including this one; when the
    /// remembered history does not fit, the older inputs follow in more bundles, at most
    /// [`crate::tick::MAX_INPUT_BUNDLES_PER_SEND`] in all, so large inputs keep their redundancy
    /// instead of failing. An input too large for a datagram on its own goes on the reliable
    /// channel instead (`tick u64 | input`, at most [`crate::tick::MAX_RELIABLE_INPUT_BYTES`]
    /// encoded bytes): on loss it arrives a resend later, but intact and on its tick. A send that
    /// fails leaves the history as it was, so one refused input never blocks the next.
    ///
    /// A spectator sends no gameplay input (wire 7 N-27, ADR-11576): for a client that joined as
    /// [`PeerRole::Spectator`], or that the server's accept classed as one, the input is held back,
    /// nothing is queued and [`Self::inputs_withheld`] counts it; the call still returns `Ok` once
    /// connected, so a game loop shared by players and spectators needs no branch.
    pub fn send_input(&mut self, tick: u64, input: G::Input) -> Result<(), SendError> {
        let _span = tracing::trace_span!("regia_net::client_send_input").entered();
        if self.withhold_spectator_input
            && (self.config.role == PeerRole::Spectator || self.class.role() == PeerRole::Spectator)
        {
            if self.conn.is_none() {
                return Err(SendError::NotConnected);
            }
            self.inputs_withheld += 1;
            return Ok(());
        }
        // Several samples in one frame can also be a normal lead adjustment. Classify the
        // gap once, so all substeps at this timestamp share the same catch-up decision.
        if self.last_input_ms != Some(self.now_ms) {
            self.catchup_frame = self
                .last_input_ms
                .is_some_and(|last| self.now_ms.saturating_sub(last) >= (2.0 * self.tick_ms()).ceil() as u64);
            self.last_input_ms = Some(self.now_ms);
        }
        self.last_input_resend_ms = Some(self.now_ms);
        self.stall_input_resends = 0;
        let header_bytes = self.header_bytes();
        if self.capture.is_some()
            && let Ok(bytes) = input.to_bytes()
        {
            self.record(|| CaptureRecord::Input { tick, bytes });
        }
        self.note_delivered_inputs();
        let conn = self.conn.as_mut().ok_or(SendError::NotConnected)?;
        let budget = input_bundle_budget(conn, header_bytes);
        // Loss-aware redundancy (spec 120 § 6.1 item 3, ADR-8312): each input rides in enough
        // datagrams for a residual loss of 0.1 % at the worse of the loss this end measured and
        // the upstream loss the server reported. The measured count also raises a configured
        // redundancy below it; older bundles of large inputs count a loss under 1 % as 1 %.
        let loss = f64::from(
            conn.stats()
                .loss_fraction
                .max(self.feedback.map_or(0.0, |f| f.upstream_loss)),
        );
        self.inputs.set_copies_floor(crate::tick::loss_aware_copies(loss));
        let copies = crate::tick::loss_aware_copies(loss.max(0.01));
        self.input_copies = copies;
        // Two fresh inputs may not share one contiguous bundle or datagram.
        // Send the held input while it is still the newest, before a sample that would
        // otherwise hide its first copy behind the trim. A refusal leaves the
        // held input available for the next flush and does not accept this one.
        if let Some((held, _)) = self.held_input {
            let held_bytes = self.inputs.newest_bytes(1);
            let input_bytes = input.to_bytes().map_or(usize::MAX, |bytes| bytes.len());
            if tick.saturating_sub(held) > 1
                || held_bytes
                    .saturating_add(input_bytes)
                    .saturating_add(crate::tick::BUNDLE_HEADER_BYTES)
                    > budget
            {
                self.emit_inputs(held, budget, copies, self.input_cadence.interval.max(1))?;
                self.held_input = None;
                self.input_cadence.last_sent_tick = Some(held);
            }
        }
        let undo = self.inputs.push_undoable(tick, input);
        // The tick numbering restarted: an acknowledgment of a bundle in flight names the old
        // numbering's ticks and must not mark the new numbering's as delivered.
        if matches!(undo, crate::tick::PushUndo::Restarted(..)) {
            self.sent_bundles.clear();
            self.pending_input_bundle = None;
        }
        // A thin uplink sends its inputs every second tick (ADR-11160 (1)): the held input
        // rides the next send's bundle, with the next tick's.
        let interval = self.update_input_cadence(header_bytes);
        let last_sent_tick = self.input_cadence.last_sent_tick;
        let holds = self.input_cadence.holds(tick);
        // An oversized input cannot ride the next input's datagram. Queue its
        // reliable first copy now instead of losing it among older redundancy.
        if holds
            && self
                .inputs
                .newest_bytes(1)
                .saturating_add(crate::tick::BUNDLE_HEADER_BYTES)
                <= budget
        {
            self.held_input = Some((tick, self.now_ms));
            // Feedback may name this held tick as its p5 witness. Its sampling
            // offset is fixed now, not when a later bundle finally carries it.
            let offset = tick as f64 - self.now_ms as f64 / self.tick_ms();
            let lead_used = self.input_lead_ticks() as f64;
            let rate_epoch = self.clock.as_ref().map_or(0, ClockFilter::rate_epoch);
            self.lead
                .note_stamp_with_lead(tick, offset, lead_used, rate_epoch);
            return Ok(());
        }
        self.input_cadence.last_sent_tick = Some(tick);
        match self.emit_inputs(tick, budget, copies, interval) {
            Ok(()) => {
                self.held_input = None;
                Ok(())
            }
            Err(e) => {
                self.inputs.undo(undo);
                self.input_cadence.last_sent_tick = last_sent_tick;
                Err(e)
            }
        }
    }

    /// Runs the thin-uplink input cadence (ADR-11160 (1), (2)) for inputs that leave as essential
    /// messages instead of through [`Self::send_input`], such as the ECS prediction stream's input
    /// frames, and returns the send interval in ticks (1: every tick). Like [`Self::send_input`]
    /// it sets the acknowledgment ride to one interval while that is over a tick. 1 while not
    /// connected.
    pub fn update_essential_input_cadence(&mut self) -> u32 {
        let header_bytes = self.header_bytes();
        self.update_input_cadence(header_bytes)
    }

    /// The input send interval (ADR-11160 (1)) from the uplink's capacity (packet dispersion,
    /// `Connection::path_capacity_bytes_per_second`) and the controller's target; no target
    /// while the controller is off or in its first flight. It also sets the acknowledgment ride
    /// (ADR-11160 (2)): one send interval while it is over one tick, so the acknowledgments ride
    /// the input datagrams.
    fn update_input_cadence(&mut self, header_bytes: usize) -> u32 {
        let Some(conn) = self.conn.as_mut() else {
            return 1;
        };
        let cc = conn.rate_controller();
        let on = conn.pacing_rate_bytes_per_second().is_some();
        let target = (on && !cc.first_flight()).then(|| f64::from(cc.target_bytes_per_second()));
        // The uplink's capacity from packet dispersion (two packets of one poll a serialization
        // apart at the server). What the path carried is no capacity reading for a client that
        // sends little: the uplink trim's carried rate during bad-wifi's fades and the
        // controller's bottleneck estimate behind asym-bufferbloat's downlink queue are the
        // client's own rate, and inputs every second tick there missed the input bar.
        let capacity = conn.path_capacity_bytes_per_second(self.now_ms);
        let datagram =
            crate::cc::DATAGRAM_OVERHEAD_BYTES + header_bytes + crate::connection::PACKET_HEADER_BYTES;
        let interval = match target {
            Some(_) => self
                .input_cadence
                .update(self.now_ms, capacity, target, datagram, self.tick_rate_hz),
            // The first flight: as before it (interval 1 at a connect); the controller off: 1.
            None if on => self.input_cadence.interval.max(1),
            None => self
                .input_cadence
                .update(self.now_ms, None, None, datagram, self.tick_rate_hz),
        };
        let ride = if interval > 1 {
            (f64::from(interval) * 1000.0 / f64::from(self.tick_rate_hz.max(1))).ceil() as u64
        } else {
            0
        };
        conn.set_ack_ride_ms(ride);
        interval
    }

    /// Sends the input bundles of one input send, `tick` the newest input (ADR-7896,
    /// ADR-11022, ADR-11088), at `interval` ticks per send (ADR-11160 (1)).
    fn emit_inputs(&mut self, tick: u64, budget: usize, copies: u8, interval: u32) -> Result<(), SendError> {
        let header_bytes = self.header_bytes();
        let sends_hz = self.tick_rate_hz.max(1).div_ceil(interval.max(1));
        let handshake_bound = self.handshake_round_trip_bound_ms();
        let tick_ms = self.tick_ms();
        let lead_used = self.input_lead_ticks() as f64;
        let rate_epoch = self.clock.as_ref().map_or(0, ClockFilter::rate_epoch);
        let conn = self.conn.as_mut().ok_or(SendError::NotConnected)?;
        // Input redundancy sized to the uplink (ADR-11022, ADR-11049): while the client overfills
        // its path, one bundle of a share of what the path carries per tick, so the redundancy
        // does not keep the queue full; it still carries the newest few inputs. The trim ends
        // once what this send would carry untrimmed (every bundle the copy count asks for) fits.
        let queue_ms = conn
            .pacing_rate_bytes_per_second()
            .map(|_| conn.rate_controller().queue_delay_ms());
        let capacity = conn.path_capacity_bytes_per_second(self.now_ms);
        let queued_connect =
            self.input_startup
                .limits_copies(conn, self.now_ms, handshake_bound, tick_ms, capacity);
        self.inputs.cap_large_repeats_before = (queue_ms.is_some() && queued_connect).then_some(tick);
        let untrimmed =
            self.inputs
                .send_bytes(budget, crate::tick::MAX_INPUT_BUNDLES_PER_SEND, copies) as f64
                * f64::from(sends_hz);
        // A send rate over the uplink's measured capacity overfills it now (ADR-11160 (4)):
        // the trim need not wait for the 2 s shortfall reading (a thin link's connect filled its
        // queue in that time, 39 kB in one second on an 8 kB/s uplink).
        let datagram =
            crate::cc::DATAGRAM_OVERHEAD_BYTES + header_bytes + crate::connection::PACKET_HEADER_BYTES;
        let wire = untrimmed + (datagram as f64) * f64::from(sends_hz);
        let over_capacity = capacity.filter(|c| wire > crate::tick::UPLINK_CAPACITY_SHARE * c);
        // A packet train's narrow-path rate is a measurement of the bottleneck and trims at
        // once, before any queue stands (a thin link's connect). A passive packet-pair sample
        // is not: per-packet jitter spreads a pair that met no bottleneck, and on a fast link
        // with 20 % random loss one such sample read 56 kB/s against 97 kB/s sent, so every
        // input went out once. That reading trims only behind a standing queue (ADR-16164).
        let unconfirmed = over_capacity.is_some()
            && !crate::tick::capacity_reading_trims(conn.narrow_path_measured(), queue_ms);
        if unconfirmed {
            self.uplink_trims_unconfirmed += 1;
        }
        let over_capacity = over_capacity.filter(|_| !unconfirmed);
        let trim = self.uplink_trim.update(
            self.now_ms,
            queue_ms,
            conn.rate_controller().loss_fraction(),
            conn.rate_controller().carried_bytes_per_second(),
            conn.uplink_overfill_bytes_per_second().or(over_capacity),
            untrimmed,
        );
        // The newest few inputs ride whatever the trim, but an older one larger than the trim's
        // share of a send is not repeated (ADR-11088): it rode once as the newest, and three
        // copies of a 1 KiB input in three ticks overran a 64 kbit/s uplink on their own.
        // The floor is the inputs of the newest 3 sends (ADR-11160 (1)): at one send every second
        // tick that is the newest 6 inputs, so each input still rides in 3 datagrams.
        let floor_inputs = crate::tick::UPLINK_TRIM_MIN_INPUTS * interval.max(1) as usize;
        let trim = match (trim, conn.input_rate_during_order()) {
            (Some(rate), Some(share)) => Some(rate.min(share)),
            (rate, share) => rate.or(share),
        };
        let floor_bytes = match trim {
            Some(rate) => self
                .inputs
                .newest_bytes_within(floor_inputs, crate::tick::uplink_share_per_send(sends_hz, rate)),
            None => self.inputs.newest_bytes(floor_inputs),
        };
        // A held input has not sent even its first copy. It is not redundancy:
        // protect both fresh inputs from the trim, including a large held one.
        let held_first = self.held_input.is_some_and(|(held, _)| held != tick);
        let fresh_bytes = self.inputs.newest_bytes(if held_first { 2 } else { 1 });
        let (budget, max_bundles) =
            crate::tick::uplink_input_budget(budget, floor_bytes.max(fresh_bytes), sends_hz, trim);
        let (budget, max_bundles) = if conn.measuring_delivery() && !conn.delivery_train_lost() {
            // Before the path answers, the first copies still leave; limit how
            // much earlier input can queue in front of the measurement. A train lost
            // whole was made of inputs: their redundancy is what repairs it.
            let recent = self.inputs.newest_bytes_within(floor_inputs, budget / 4);
            (
                budget.min(
                    fresh_bytes
                        .max(recent)
                        .saturating_add(crate::tick::BUNDLE_HEADER_BYTES),
                ),
                1,
            )
        } else {
            (budget, max_bundles)
        };
        let bundles = self.inputs.plan_bundles(budget, max_bundles, copies);
        // The bundle that carries this tick (the first, unless it was older than the newest).
        let carrier = bundles.iter().position(|b| b.iter().any(|(t, _)| t == tick));
        // This input goes first, on whichever lane holds it; only its refusal fails the send.
        let sent = if let Some(carrier) = carrier {
            let trimmed = bundles
                .first()
                .is_some_and(|b| b.inputs.len() < self.inputs.len());
            let bundle = bundles.get(carrier);
            // Replace only unsent bundles fully covered by this catch-up frame (ADR-17190).
            let superseded = bundle
                .filter(|_| self.catchup_frame)
                .and_then(|b| b.last_tick().map(|last| (b.first_tick, last)))
                .and_then(|(first, last)| {
                    self.pending_input_bundle.filter(|&(prev_id, pf, pl, at_ms)| {
                        at_ms == self.now_ms && first <= pf && last >= pl && conn.is_essential_queued(prev_id)
                    })
                });
            let bytes = bundle.map(encode_bundle).unwrap_or_default();
            conn.queue_unreliable(bytes, header_bytes, true).map(|id| {
                if let Some((prev_id, first, last, _)) = superseded {
                    conn.cancel_essential(prev_id);
                    self.inputs.cancel_queued_copy(first, last);
                    if let Some(pos) = self.sent_bundles.iter().position(|b| b.0 == prev_id) {
                        self.sent_bundles.remove(pos);
                    }
                    self.catchup_inputs_coalesced = self.catchup_inputs_coalesced.saturating_add(1);
                }
                self.pending_input_bundle =
                    bundle.and_then(|b| b.last_tick().map(|last| (id, b.first_tick, last, self.now_ms)));
                self.totals.input_bundles_trimmed += u64::from(trimmed);
                if let Some(bundle) = bundle {
                    self.inputs.note_queued(bundle);
                }
                note_bundle(&mut self.sent_bundles, id, bundle);
            })
        } else {
            match self.inputs.get(tick) {
                Some(newest) => encode_reliable_input(LANE_INPUT_RELIABLE, tick, newest)
                    .and_then(|bytes| conn.send(RELIABLE_INPUT_CHANNEL, bytes, header_bytes))
                    .map(|()| self.totals.reliable_inputs += 1),
                None => Ok(()),
            }
        };
        sent?;
        // The stamp offset (tick minus the local clock) corrects the lead (ADR-8077).
        let offset = tick as f64 - self.now_ms as f64 / (1000.0 / f64::from(self.tick_rate_hz.max(1)));
        self.lead
            .note_stamp_with_lead(tick, offset, lead_used, rate_epoch);
        // The older inputs are redundancy only: a full queue may refuse one after the
        // newest was accepted. Only a queued bundle spends its inputs' copies (ADR-11288).
        for (i, bundle) in bundles.iter().enumerate() {
            if Some(i) != carrier
                && let Ok(id) = conn.queue_unreliable(encode_bundle(bundle), header_bytes, true)
            {
                self.inputs.note_queued(bundle);
                note_bundle(&mut self.sent_bundles, id, Some(bundle));
            }
        }
        // Both input lanes end the server's startup grace (ADR-11739).
        self.note_started_sending();
        Ok(())
    }

    /// Drops the inputs whose bundle's datagram the server acknowledged (ADR-11160 (3)): they
    /// arrived, so they are never repeated, a round trip after they left instead of at the
    /// server's next input feedback (every 250 ms). While the feedback alone acknowledged them,
    /// a thin uplink's first second repeated up to 15 inputs in every datagram (twice what a
    /// 64 kbit/s link carries) and filled its queue.
    fn note_delivered_inputs(&mut self) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        for id in conn.take_acked_essential() {
            if let Some(pos) = self.sent_bundles.iter().position(|b| b.0 == id)
                && let Some((_, first, last)) = self.sent_bundles.remove(pos)
            {
                self.inputs.delivered(first, last);
            }
        }
    }

    /// Sends an input the cadence held once it has waited its interval (ADR-11160 (1)): the
    /// game handed over no later input to carry it.
    fn release_held_input(&mut self, now_ms: u64) {
        let Some((tick, at)) = self.held_input else {
            return;
        };
        let interval = self.input_cadence.interval.max(1);
        let wait = (f64::from(interval - 1) * 1000.0 / f64::from(self.tick_rate_hz.max(1))).ceil() as u64;
        if now_ms < at.saturating_add(wait) {
            return;
        }
        self.note_delivered_inputs();
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let budget = input_bundle_budget(conn, self.header_bytes());
        if self
            .emit_inputs(tick, budget, self.input_copies, interval)
            .is_ok()
        {
            self.held_input = None;
            self.input_cadence.last_sent_tick = Some(tick);
        }
    }

    /// Bytes an input bundle may take in one datagram on the current link (bundle header
    /// included; the lane byte and every endpoint, packet and record header already taken out).
    /// `None` before the client is connected. An input whose encoding is larger than this minus
    /// [`crate::tick::BUNDLE_HEADER_BYTES`] travels on the reliable input lane (ADR-7896).
    pub fn input_bundle_budget(&self) -> Option<usize> {
        self.conn
            .as_ref()
            .map(|conn| input_bundle_budget(conn, self.header_bytes()))
    }

    /// Closes the connection and tells the server. Call [`NetClient::flush`] afterwards.
    pub fn disconnect(&mut self) {
        self.send_goodbye();
        self.end(ClientEnd::Closed);
    }

    /// Sends the goodbye notice (three copies; they are not acknowledged) while connected.
    fn send_goodbye(&mut self) {
        if self.is_connected() {
            for _ in 0..3 {
                // A sealed goodbye gets a fresh counter each time, or the copies would be replays.
                let bytes = match &mut self.keys {
                    ClientKeys::Sealed(link) => link
                        .seal(SealedKind::Disconnect, &[DisconnectReason::Left.to_u8()])
                        .ok(),
                    _ => {
                        let mut w = WireWriter::new();
                        w.raw(&connected_header(PacketKind::Disconnect, self.token));
                        w.u8(DisconnectReason::Left.to_u8());
                        Some(w.finish())
                    }
                };
                if let Some(bytes) = bytes {
                    self.totals.sealed_out += u64::from(self.is_sealed());
                    self.emit(bytes);
                }
            }
        }
    }

    fn end(&mut self, why: ClientEnd) {
        if matches!(self.state, ClientState::Ended(_)) {
            return;
        }
        tracing::info!(target: "regia_net", server = %self.server, reason = why.as_str(), "client ended");
        self.record(|| CaptureRecord::Ended {
            code: why.as_str().to_owned(),
        });
        self.state = ClientState::Ended(why.clone());
        self.conn = None;
        self.keys = ClientKeys::Plain;
        self.first_exchange = None;
        self.resume = ResumeStage::Off;
        self.events.push_back(ClientEvent::Ended(why));
    }

    fn emit(&mut self, bytes: Vec<u8>) {
        if self.replay.is_some() {
            // A replay sends nothing: the capture already holds what the server answered.
            self.totals.datagrams_out += 1;
            return;
        }
        for (bytes, dest) in self.conditioner.process(bytes, self.server, self.now_ms) {
            self.write_socket(&bytes, dest);
        }
    }

    fn write_socket(&mut self, bytes: &[u8], dest: SocketAddr) {
        if self.replay.is_some() {
            self.totals.datagrams_out += 1;
            return;
        }
        match self.socket.send_to(bytes, dest) {
            Ok(()) => self.totals.datagrams_out += 1,
            Err(e) => {
                self.totals.socket_errors += 1;
                self.totals.socket_drops += 1;
                tracing::debug!(error = %e, "regia_net client send error");
            }
        }
    }

    /// Reads every waiting datagram from the server and checks the timeouts.
    pub fn receive(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("regia_net::client_receive").entered();
        self.now_ms = self.now_ms.max(now_ms);
        self.prev_poll_ms = self.last_poll_ms;
        if let Some(conn) = self.conn.as_mut() {
            // The poll's wait, for the transit deviation (ADR-10518).
            conn.note_poll(self.now_ms);
        }
        self.credit_connect_stall();
        let started = *self.started_ms.get_or_insert(self.now_ms);
        self.unreliable_this_receive = 0;
        self.reliable_this_receive = 0;
        self.decompressed_this_receive = 0;
        let now = self.now_ms;
        self.record(|| CaptureRecord::Receive { at_ms: now });
        if self.replay.is_some() {
            self.replay_receive();
            let silent_ms = self.now_ms.saturating_sub(self.last_heard_ms);
            let expired = match self.server_timeout {
                PeerTimeout::Default => silent_ms >= self.config.timeout_ms,
                _ => self.silence_policy().is_some_and(|t| silent_ms >= t.timeout_ms),
            };
            if matches!(self.state, ClientState::Connected { .. }) && expired {
                self.end(ClientEnd::Disconnected(DisconnectReason::Timeout));
            }
            return;
        }
        // ADR-11098: an unread socket can hold valid but stale packets after
        // the server forgot this peer. Check the local polling gap before they can refresh
        // last_heard_ms. This uses only the local clock, never an unauthenticated reset.
        // The gap is judged by the same policy as silence (timeout plus the startup grace
        // floor): the server last heard from us no later than our previous poll, so when
        // that policy has expired here it has expired the peer there too, while a slow
        // loader inside its grace keeps its link.
        // A `Never` override (ADR-16453) skips it: that link's server is in this process and
        // stalled with it.
        let timeouts = self.silence_policy();
        if self.is_connected()
            && let Some(timeouts) = timeouts
            && self
                .prev_poll_ms
                .is_some_and(|last| timeouts.expired(self.now_ms, self.joined_ms, last, self.started))
        {
            self.end(ClientEnd::Disconnected(DisconnectReason::Timeout));
            return;
        }
        let mut buf = [0u8; MAX_DATAGRAM_BYTES];
        for _ in 0..1024 {
            match self.socket.recv_from(&mut buf) {
                Ok(Some((n, from))) => {
                    self.totals.datagrams_in += 1;
                    if from != self.server {
                        if !self.on_candidate_datagram(&buf[..n], from) {
                            self.totals.foreign += 1;
                        }
                        continue;
                    }
                    self.handle_datagram(&buf[..n]);
                }
                Ok(None) => break,
                Err(e) => {
                    self.totals.socket_errors += 1;
                    tracing::debug!(error = %e, "regia_net client receive error");
                    break;
                }
            }
        }
        if self.is_connected()
            && !self.interrupted
            && self
                .silence_policy()
                .is_some_and(|t| self.now_ms.saturating_sub(self.last_heard_ms) >= t.interrupt_ms)
        {
            self.interrupted = true;
            if let Some(conn) = self.conn.as_mut() {
                conn.set_interrupted(true, self.now_ms);
            }
            self.events.push_back(ClientEvent::PeerInterrupted);
            if let Some(change) = self.quality.set_interrupted(true, self.now_ms) {
                self.push_quality(change);
            }
        }
        if self.is_connected()
            && let Some(conn) = self.conn.as_mut()
        {
            let fb = self.feedback;
            let inputs = fb
                .filter(|f| f.margin_samples > 0 || f.inputs_missing > 0)
                .map(|f| InputTotals {
                    server_tick: f.server_tick,
                    late: f.inputs_late,
                    missing: f.inputs_missing,
                    graded_missing: f.inputs_missing,
                    margin_p5: f.margin_p5,
                });
            // A client that sends no inputs is idle: the ticks the server simulates without
            // them are its own silence, not the link's (ADR-10518).
            if self
                .last_input_ms
                .is_none_or(|t| self.now_ms.saturating_sub(t) >= crate::quality::INPUT_IDLE_MS)
            {
                self.quality.note_input_idle(self.now_ms);
            }
            if let Some(change) = self
                .quality
                .sample(self.now_ms, conn, inputs, fb.map(|f| f.upstream_loss))
            {
                self.push_quality(change);
            }
        }
        // A probe nobody answered: the server predates it (spec 120 § 12.2).
        if self
            .probe_wait
            .is_some_and(|w| self.now_ms.saturating_sub(w.started_ms) >= PROBE_WAIT_MS)
        {
            self.resolve_mismatch(None);
        }
        // A handshake step handled above restarts the connect timeout (`handshake_advanced`).
        let started = self.started_ms.unwrap_or(started);
        match self.state {
            ClientState::Connecting
                if self.now_ms.saturating_sub(started) >= self.config.connect_timeout_ms =>
            {
                self.end(ClientEnd::ConnectTimeout);
            }
            ClientState::Connected { .. }
                if self.silence_policy().is_some_and(|t| {
                    t.expired(self.now_ms, self.joined_ms, self.last_heard_ms, self.started)
                }) =>
            {
                self.end(ClientEnd::Disconnected(DisconnectReason::Timeout));
            }
            _ => {}
        }
    }

    fn handle_datagram(&mut self, datagram: &[u8]) {
        if is_probe_answer(datagram) {
            self.on_probe_answer(datagram);
            return;
        }
        let Some((kind, body)) = split_datagram(datagram) else {
            self.totals.foreign += 1;
            return;
        };
        let connecting = matches!(self.state, ClientState::Connecting);
        let connected = self.is_connected();
        match (kind, connecting, connected) {
            (PacketKind::Challenge, true, _) => match Challenge::decode_with_presentation(body) {
                Ok((ch, capable)) if ch.client_nonce == self.client_nonce => {
                    self.presentation_capable |= capable;
                    self.on_challenge(ch);
                }
                _ => self.totals.malformed += 1,
            },
            (PacketKind::KeyReply, true, _) => match KeyReply::decode(body) {
                Ok(reply) if reply.client_nonce == self.client_nonce => self.on_key_reply(&reply),
                _ => self.totals.malformed += 1,
            },
            (PacketKind::ResumeReply, true, _) => match ResumeReply::decode(body) {
                Ok(reply) if reply.client_nonce == self.client_nonce => self.on_resume_reply(&reply),
                _ => self.totals.malformed += 1,
            },
            (PacketKind::ResumeRetry, true, _) => match ResumeRetry::decode(body) {
                Ok(retry) if retry.client_nonce == self.client_nonce => self.on_resume_retry(retry),
                _ => self.totals.malformed += 1,
            },
            (PacketKind::Sealed, _, _) => self.on_sealed(body),
            // Once a key exchange started, or on a link that must be sealed, a plain `Accept`
            // proves nothing: anyone who read the request nonce can write one. A plain `Deny`
            // still counts until the keys exist: the server may refuse before any curve work.
            (PacketKind::Accept, true, _)
                if !matches!(self.keys, ClientKeys::Plain) || self.crypto_required() =>
            {
                self.totals.auth_failed += 1;
            }
            (PacketKind::Deny, true, _) if self.is_sealed() => self.totals.auth_failed += 1,
            (PacketKind::Payload | PacketKind::Disconnect, _, true) if self.is_sealed() => {
                self.totals.auth_failed += 1;
            }
            // The server accepts a challenge response, so an accept before any challenge did not
            // come from it.
            (PacketKind::Accept, true, _) => match Accept::decode(body) {
                Ok(acc) if acc.client_nonce == self.client_nonce && self.challenge.is_some() => {
                    self.on_accept(acc);
                }
                _ => self.totals.malformed += 1,
            },
            (PacketKind::Deny, true, _) => match Deny::decode_extended(body) {
                // A link that must be sealed takes a plain refusal only for a reason the server
                // sends before the keys exist; the rest come sealed.
                Ok((deny, _, _))
                    if deny.client_nonce == self.client_nonce
                        && self.crypto_required()
                        && !deny.reason.sent_before_keys() =>
                {
                    self.totals.auth_failed += 1;
                }
                Ok((deny, stamp, ext)) if deny.client_nonce == self.client_nonce => {
                    self.on_deny(deny, stamp, ext);
                }
                _ => self.totals.malformed += 1,
            },
            (PacketKind::Payload, _, true) => self.on_payload(body),
            (PacketKind::Disconnect, _, true) if body.get(..4) == Some(&self.token.to_le_bytes()[..]) => {
                self.on_goodbye(body.get(4).copied());
            }
            // Late handshake replies after the accept, or traffic after the end: ignore.
            _ => {}
        }
    }

    /// A datagram from an address that is not the server's, once connected: the server's address
    /// may have changed (its NAT moved it, a multi-homed host answered from another interface), or
    /// someone copied a server record and raced it from elsewhere. A record that is the server's
    /// newest and authentic (on a plain link: the session token and a newer packet sequence) makes
    /// the address a candidate (ADR-8299): its content is delivered, the client keeps sending to
    /// the validated address and probes the candidate alone, and moves when a record from the
    /// candidate acknowledges the probe. `false` for anything else (counted as foreign).
    fn on_candidate_datagram(&mut self, datagram: &[u8], from: SocketAddr) -> bool {
        if !self.is_connected() {
            return false;
        }
        let Some((kind, body)) = split_datagram(datagram) else {
            return false;
        };
        let now = self.now_ms;
        // An address that already authenticated a record is past the trial budget (ADR-8422).
        let known = self.path.is_candidate(from, now);
        let unsealed = matches!(self.keys, ClientKeys::Plain);
        let plain = match (kind, &mut self.keys) {
            (PacketKind::Sealed, ClientKeys::Sealed(link)) => {
                let Some(header) = SealedHeader::parse(body) else {
                    return false;
                };
                if header.token != self.token {
                    return false;
                }
                if !(known || self.path_limiter.admit(self.token, from, now))
                    || link
                        .newest_counter()
                        .is_some_and(|n| header.record_counter() <= n)
                {
                    self.totals.rebinds_refused += 1;
                    return true;
                }
                let opened = link.open(header);
                if opened.is_err() {
                    self.totals.rebinds_refused += 1;
                }
                match self.totals.note_open(opened) {
                    Some((SealedKind::Payload, plain)) => plain,
                    // An authentic goodbye is the server's, whichever address carried it.
                    Some((SealedKind::Disconnect, plain)) => {
                        self.on_goodbye(plain.first().copied());
                        return true;
                    }
                    Some(_) | None => return true,
                }
            }
            (PacketKind::Payload, ClientKeys::Plain) => {
                if body.get(..4) != Some(&self.token.to_le_bytes()[..]) {
                    return false;
                }
                let packet = &body[4..];
                let newer = self.conn.as_ref().is_some_and(|c| c.is_newer_packet(packet));
                if !(known || self.path_limiter.admit(self.token, from, now)) || !newer {
                    self.totals.rebinds_refused += 1;
                    return true;
                }
                packet.to_vec()
            }
            _ => return false,
        };
        if self.path.validates(from, &plain) {
            // A plain link's packets held from the candidate (KI-NT-018, ADR-10077); none on a
            // sealed link.
            let held = self.path.take_held(from);
            self.path.moved(now);
            // A port-only change keeps the round-trip estimate (RFC 9000 § 9.4; ADR-8422).
            if self.server.ip() != from.ip()
                && let Some(conn) = self.conn.as_mut()
            {
                conn.path_changed();
            }
            let old = std::mem::replace(&mut self.server, from);
            self.totals.rebinds += 1;
            tracing::info!(target: "regia_net", %old, new = %from, "server moved to a validated address");
            // Held packets in arrival order, then the one that validated the candidate.
            for p in &held {
                self.deliver(p);
            }
            self.deliver(&plain);
            return true;
        }
        self.path.note(from, datagram.len(), now);
        if unsealed {
            // A plain packet has no tag: nothing proves it is the server's until a packet from
            // `from` answers the probe, so it is held, not applied (KI-NT-018, ADR-10077); past
            // the hold's bound it is dropped.
            if !self.path.hold(from, &plain) {
                self.totals.rebinds_refused += 1;
            }
        } else {
            self.deliver(&plain);
        }
        self.probe_server_path(from);
        true
    }

    /// Sends one probe to candidate server address `to` when due and within three times the bytes
    /// it sent (RFC 9000 § 8.1).
    fn probe_server_path(&mut self, to: SocketAddr) {
        let now = self.now_ms;
        let len = self.header_bytes() + crate::connection::PACKET_HEADER_BYTES;
        if !self.path.get(to).is_some_and(|c| c.may_probe(len, now)) {
            return;
        }
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let probe = match &mut self.keys {
            ClientKeys::Sealed(link) => {
                let reserved = [0u8; SEALED_RESERVED_HEADER_BYTES];
                let (seq, packet) = conn.path_probe(now, &reserved);
                link.seal(SealedKind::Payload, &packet[SEALED_RESERVED_HEADER_BYTES..])
                    .ok()
                    .map(|bytes| (seq, bytes))
            }
            _ => Some(conn.path_probe(now, &connected_header(PacketKind::Payload, self.token))),
        };
        let Some((seq, bytes)) = probe else {
            return;
        };
        if matches!(self.keys, ClientKeys::Sealed(_)) {
            self.totals.sealed_out += 1;
        }
        self.path.probed(to, seq, bytes.len(), now);
        self.totals.path_probes += 1;
        for (bytes, dest) in self.conditioner.process(bytes, to, now) {
            self.write_socket(&bytes, dest);
        }
    }

    /// Replay: the records of the next captured receive (see [`NetClient::replay`]).
    fn replay_receive(&mut self) {
        let now = self.now_ms;
        let Some(feed) = self.replay.as_mut() else {
            return;
        };
        // Skip what the client and game wrote after the last receive (inputs, flushes, frames,
        // ends): the replay writes its own, and the comparison reads both.
        loop {
            match feed.records.front() {
                Some(CaptureRecord::Receive { .. }) | None => break,
                Some(_) => {
                    feed.records.pop_front();
                }
            }
        }
        match feed.records.pop_front() {
            Some(CaptureRecord::Receive { at_ms }) => {
                if at_ms != now {
                    feed.time_mismatches += 1;
                }
            }
            _ => {
                feed.overruns += 1;
                return;
            }
        }
        loop {
            let Some(feed) = self.replay.as_mut() else {
                return;
            };
            let next = match feed.records.front() {
                Some(
                    CaptureRecord::Accept { .. }
                    | CaptureRecord::Deny { .. }
                    | CaptureRecord::Packet { .. }
                    | CaptureRecord::Goodbye { .. }
                    | CaptureRecord::Ended { .. }
                    | CaptureRecord::Handshake { .. },
                ) => feed.records.pop_front(),
                _ => None,
            };
            let Some(record) = next else {
                return;
            };
            // The handshake's round trip is no datagram: it is what the run's handshake
            // measured, for the accept behind it (ADR-10231).
            if let CaptureRecord::Handshake { rtt_ms } = record {
                self.handshake_rtt_ms = Some(rtt_ms);
                continue;
            }
            self.totals.datagrams_in += 1;
            let connecting = matches!(self.state, ClientState::Connecting);
            match record {
                CaptureRecord::Accept { sealed, datagram } if connecting => {
                    match split_datagram(&datagram).map(|(_, body)| Accept::decode(body)) {
                        Some(Ok(acc)) => {
                            self.replay_sealed = sealed;
                            self.on_accept(acc);
                        }
                        _ => self.totals.malformed += 1,
                    }
                }
                CaptureRecord::Deny { datagram } if connecting => {
                    match split_datagram(&datagram).map(|(_, body)| Deny::decode_extended(body)) {
                        Some(Ok((deny, stamp, ext))) => self.on_deny(deny, stamp, ext),
                        _ => self.totals.malformed += 1,
                    }
                }
                CaptureRecord::Packet { bytes } if self.is_connected() => self.deliver(&bytes),
                CaptureRecord::Goodbye { reason } if self.is_connected() => self.on_goodbye(reason),
                // A captured end while connecting came from the handshake, which a replay does not
                // run; an end after the accept is the replay's own to reach.
                CaptureRecord::Ended { code } if connecting => self.end(replayed_end(&code)),
                _ => {}
            }
        }
    }

    fn on_deny(&mut self, deny: Deny, server: Option<VersionStamp>, server_ext: Option<VersionExtension>) {
        self.record(|| CaptureRecord::Deny {
            datagram: match (&server, &server_ext) {
                (Some(stamp), Some(ext)) => deny.to_datagram_extended(stamp, ext),
                (Some(stamp), None) => deny.to_datagram_with_stamp(stamp),
                (None, _) => deny.to_datagram(),
            },
        });
        let mismatch = deny.reason == DenyReason::ProtocolMismatch;
        // The server's typed reason (ADR-16185); a sealed `build_mismatch` deny is one by itself.
        self.refusal = server_ext.and_then(|ext| ext.refusal).or(match deny.reason {
            DenyReason::BuildMismatch => Some(RefusalReason::BuildMismatch),
            _ => None,
        });
        self.end(ClientEnd::Denied {
            reason: deny.reason,
            detail: deny.detail,
        });
        if !mismatch {
            return;
        }
        match server {
            // The server stamped its deny: both versions are known now.
            Some(stamp) => self.resolve_mismatch(Some(stamp)),
            // A server that predates stamps; ask it with the version probe (spec 120 § 12.2).
            None => {
                self.probe_wait = Some(ProbeWait {
                    nonce: fresh_nonce(),
                    started_ms: self.now_ms,
                    last_sent_ms: None,
                });
            }
        }
    }

    /// A probe answer from the server (plaintext, before any other parsing).
    fn on_probe_answer(&mut self, datagram: &[u8]) {
        let Some(wait) = self.probe_wait else {
            self.totals.foreign += 1;
            return;
        };
        match ProbeAnswer::decode(datagram) {
            Ok(answer) if answer.nonce == wait.nonce => self.resolve_mismatch(Some(answer.stamp)),
            _ => self.totals.malformed += 1,
        }
    }

    /// Records the refusal's versions and raises [`ClientEvent::VersionMismatch`]. `None`: the
    /// server did not answer the probe, so it predates it and is older than this build.
    fn resolve_mismatch(&mut self, server: Option<VersionStamp>) {
        self.probe_wait = None;
        let report = VersionMismatchReport::new(Some(self.version_stamp()), server);
        // A server that sent no typed reason: the versions name one.
        if self.refusal.is_none() {
            self.refusal = Some(RefusalReason::from_side(report.side));
        }
        tracing::info!(
            target: "regia_net",
            server = %self.server,
            side = report.side.as_str(),
            message = report.message.as_str(),
            "version mismatch"
        );
        self.events.push_back(ClientEvent::VersionMismatch {
            server_game_version: report.server.as_ref().map(VersionStamp::display_version),
            ours: self.version_stamp().display_version(),
            server_is_older: report.server_is_older,
            side: report.side,
            message: report.message.clone(),
        });
        self.version_mismatch = Some(report);
    }

    /// Sends the version probe while it waits; gives up after `PROBE_WAIT_MS`.
    fn drive_probe(&mut self, now: u64) {
        let Some(mut wait) = self.probe_wait else {
            return;
        };
        if now.saturating_sub(wait.started_ms) >= PROBE_WAIT_MS {
            self.resolve_mismatch(None);
            return;
        }
        if wait
            .last_sent_ms
            .is_none_or(|t| now.saturating_sub(t) >= PROBE_RESEND_MS)
        {
            wait.last_sent_ms = Some(now);
            self.probe_wait = Some(wait);
            let request = ProbeRequest { nonce: wait.nonce }.to_datagram();
            self.emit(request);
        }
    }

    fn on_goodbye(&mut self, reason: Option<u8>) {
        self.record(|| CaptureRecord::Goodbye { reason });
        let reason = reason.map_or(DisconnectReason::Left, DisconnectReason::from_u8);
        self.end(ClientEnd::Disconnected(reason));
    }

    /// The server's choice. A plain `Challenge` is cleartext: the `ConnectRequest` nonce is
    /// readable, so anyone who saw it can write one. It is taken only when this client does not
    /// require a seal. On a link that must be sealed it is counted and ignored, and the attempt
    /// waits for a `CRYPTO_VERSION` challenge. Ending here would let the forgery abort the
    /// handshake before that challenge arrives.
    fn on_challenge(&mut self, ch: Challenge) {
        if matches!(self.keys, ClientKeys::Sealed(_)) {
            return; // Plaintext cannot replace authenticated state.
        }
        // A challenge for this attempt's nonce while a resume flight is out: the server refused
        // the resume, or another build answered the `ConnectRequest` beside it. The full
        // handshake runs from here; the flight stays for a `ResumeReply` that still opens, until
        // the full handshake has keys of its own (ADR-8858 A6, A8).
        if let ResumeStage::Flying(attempt) = &mut self.resume
            && !attempt.refused
        {
            attempt.refused = true;
            self.totals.resume_fallbacks += 1;
        }
        if self.challenge == Some(ch) {
            if self.challenge_replaced
                && self.key_init_sent_ms.is_some()
                && self.restarts < MAX_HANDSHAKE_RESTARTS
            {
                // The server may retain the previous share on this cookie. Its refresh asks
                // for a new attempt, not more curve work on that existing pending row.
                self.restart_handshake();
                self.preserve_challenge_deadline = true;
            }
            // Ordinary duplicates retain the share, so a lost KeyReply can be retransmitted.
            return;
        }
        if self
            .first_exchange
            .as_ref()
            .is_some_and(|(first, _)| *first == ch)
        {
            // The server names the first challenge again: its share is the one it may hold.
            // Go back to that exchange instead of starting a third one.
            if let Some((first, handshake)) = self.first_exchange.take() {
                self.challenge_replaced |= self.key_init_sent_ms.is_some();
                self.keys = ClientKeys::Exchanging(handshake);
                self.challenge = Some(first);
                self.key_init_sent_ms = None;
                self.last_handshake_ms = None;
            }
            return;
        }
        if ch.crypto_version == PLAIN_VERSION {
            if self.crypto_required() {
                self.totals.auth_failed += 1;
                return;
            }
        } else if ch.crypto_version != CRYPTO_VERSION {
            self.end(ClientEnd::Denied {
                reason: DenyReason::CryptoVersionMismatch,
                detail: format!(
                    "server chose suite {}, client runs {CRYPTO_VERSION}",
                    ch.crypto_version
                ),
            });
            return;
        } else if !self.config.crypto.can_encrypt() {
            self.totals.malformed += 1; // We offered no suite, so no server may choose one.
            return;
        } else {
            let prologue = crypto::prologue(
                protocol_id::<G>(),
                self.client_nonce,
                ch.crypto_version,
                &ch.cookie,
                ch.password.as_ref(),
            );
            match ClientHandshake::start(&prologue, self.config.server_key) {
                Ok(handshake) => {
                    let previous =
                        std::mem::replace(&mut self.keys, ClientKeys::Exchanging(Box::new(handshake)));
                    // A later, equally valid challenge (the cookie's time bucket turned over
                    // between two requests) must not cost the exchange already under way: the
                    // server stores the first share it sees and answers only that one. Keep the
                    // first exchange whose KeyInit left; a second one that left is the risk the
                    // refresh rule below handles.
                    if let (ClientKeys::Exchanging(old), Some(challenge), true) =
                        (previous, self.challenge, self.key_init_sent_ms.is_some())
                    {
                        if self.first_exchange.is_none() {
                            self.first_exchange = Some((challenge, old));
                        } else {
                            self.challenge_replaced = true;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "regia_net", error = %e, "key exchange could not start");
                    self.end(ClientEnd::EncryptionUnavailable);
                    return;
                }
            }
        }
        if ch.crypto_version == PLAIN_VERSION {
            self.keys = ClientKeys::Plain;
            self.first_exchange = None;
        }
        if self.challenge.is_none() {
            if !self.preserve_challenge_deadline {
                self.handshake_advanced();
            }
            self.preserve_challenge_deadline = false;
            // What answers this challenge is a new flight. A replacement is not: the server
            // may still answer what left before it (it keeps the first share it saw), so the
            // flight keeps its first send and a leg is never read shorter than the path
            // (ADR-10096).
            self.flight_sent_ms = None;
        }
        // A replacement is not authenticated progress and must not extend the timeout.
        self.key_init_sent_ms = None;
        self.challenge = Some(ch);
        // Answer at once rather than waiting for the resend timer.
        self.last_handshake_ms = None;
    }

    /// While connecting, a gap between two polls longer than `CONNECT_STALL_MS` counts only that
    /// long against the connect timeout (ADR-3075, found by the two-machine match: a windowed client
    /// sent its challenge response, the conditioner dropped it, and its first frame then stalled
    /// 4.6 s compiling pipelines on a software renderer, so the attempt ended before the resend).
    /// The credit is bounded per gap, so a client that polls only every few seconds still times out.
    fn credit_connect_stall(&mut self) {
        let now = self.now_ms;
        if matches!(self.state, ClientState::Connecting)
            && let (Some(last), Some(started)) = (self.last_poll_ms, self.started_ms)
        {
            let gap = now.saturating_sub(last);
            if gap > CONNECT_STALL_MS {
                self.started_ms = Some(started.saturating_add(gap - CONNECT_STALL_MS).min(now));
            }
        }
        self.last_poll_ms = Some(now);
    }

    /// The handshake reached its next step (the first challenge, the key reply): the connect
    /// timeout counts again from here. A client whose frames stalled (a first frame that compiles
    /// shaders on a software renderer, ADR-3075) handles a reply that waited in the socket and
    /// then gets a full timeout for the next step, instead of giving up in the same poll. Each
    /// step happens once per attempt, so an attempt still ends within three timeouts.
    fn handshake_advanced(&mut self) {
        self.started_ms = Some(self.now_ms);
        self.note_handshake_leg();
    }

    /// A reply moved the handshake on: one round trip of the path has been seen (ADR-10096).
    /// The flight it answers first left at `flight_sent_ms`, and the reply was not in the socket
    /// at the poll before this one, so that stretch is a lower bound of the round trip however
    /// long this client's frames are (a client that stalls for seconds with the reply waiting
    /// reads no delay into it). Only a lost first copy makes a leg longer than the path, by whole
    /// resend intervals, so the connect keeps its shortest leg.
    fn note_handshake_leg(&mut self) {
        let (Some(sent), Some(prev)) = (self.flight_sent_ms.take(), self.prev_poll_ms) else {
            return;
        };
        let leg = prev.saturating_sub(sent);
        self.handshake_rtt_ms = Some(self.handshake_rtt_ms.map_or(leg, |best| best.min(leg)));
    }

    fn on_key_reply(&mut self, reply: &KeyReply) {
        let ClientKeys::Exchanging(handshake) = &mut self.keys else {
            return; // A late copy.
        };
        let mut result = handshake.read_reply(&reply.noise);
        // The server answers the share it stored. When that is the first exchange of this
        // attempt, finish on it, with the challenge it was started from (the password proof and
        // the prologue are bound to that cookie).
        if !matches!(result, Ok(_) | Err(CryptoError::KeyMismatch))
            && let Some((_, first)) = self.first_exchange.as_mut()
        {
            match first.read_reply(&reply.noise) {
                Ok(key) => {
                    if let Some((challenge, first)) = self.first_exchange.take() {
                        self.challenge = Some(challenge);
                        self.keys = ClientKeys::Exchanging(first);
                        result = Ok(key);
                    }
                }
                Err(CryptoError::KeyMismatch) => result = Err(CryptoError::KeyMismatch),
                Err(_) => {}
            }
        }
        match result {
            Ok(key) => {
                self.first_exchange = None;
                // The full handshake has its own keys: a late `ResumeReply` no longer counts.
                self.resume = ResumeStage::Off;
                self.server_key = Some(key);
                self.totals.handshakes += 1;
                self.handshake_advanced();
                let exchanging = std::mem::replace(&mut self.keys, ClientKeys::Plain);
                if let ClientKeys::Exchanging(handshake) = exchanging {
                    match handshake.into_link() {
                        Ok(mut link) => {
                            link.set_rekey_policy(self.config.rekey);
                            self.keys = ClientKeys::Sealed(Box::new(link));
                        }
                        Err(_) => self.end(ClientEnd::EncryptionUnavailable),
                    }
                }
                self.last_handshake_ms = None;
                self.flight_sent_ms = None;
            }
            Err(CryptoError::KeyMismatch) => {
                tracing::warn!(target: "regia_net", server = %self.server, "the server's key is not the pinned key");
                self.end(ClientEnd::ServerKeyMismatch);
            }
            Err(_) => self.totals.auth_failed += 1,
        }
    }

    /// The server's `ResumeRetry`: this source is outside the ticket's address block. The same
    /// flight goes again with the cookie (ADR-8858 A6); a later retry (the cookie's time bucket
    /// turned over) replaces the cookie.
    fn on_resume_retry(&mut self, retry: ResumeRetry) {
        let ResumeStage::Flying(attempt) = &mut self.resume else {
            return; // A late copy.
        };
        if attempt.refused || attempt.cookie == Some(retry.cookie) {
            return;
        }
        let first_answer = !attempt.answered;
        attempt.answered = true;
        attempt.cookie = Some(retry.cookie);
        if first_answer {
            self.started_ms = Some(self.now_ms);
            // The flight with the cookie is a new one; a second cookie is not (the server may
            // still answer the flight that carried the first).
            self.note_handshake_leg();
            self.flight_sent_ms = None;
        }
        // Answer at once rather than waiting for the resend timer.
        self.last_handshake_ms = None;
    }

    /// The server's `ResumeReply`: the second Noise message, then the sealed accept under the
    /// link it finishes. Only the server that opened the ticket knows the PSK, so a reply that
    /// opens is the server of the credential's link.
    fn on_resume_reply(&mut self, reply: &ResumeReply) {
        if matches!(self.keys, ClientKeys::Sealed(_)) {
            return; // The full handshake already has keys.
        }
        let ResumeStage::Flying(attempt) = &mut self.resume else {
            return; // A late copy.
        };
        if attempt.flight.read_reply(&reply.noise).is_err() {
            self.totals.auth_failed += 1;
            return;
        }
        let ResumeStage::Flying(attempt) = std::mem::replace(&mut self.resume, ResumeStage::Off) else {
            return;
        };
        let ResumeAttempt {
            flight, credential, ..
        } = *attempt;
        let mut link = match flight.into_link() {
            Ok(link) => link,
            Err(_) => {
                self.end(ClientEnd::EncryptionUnavailable);
                return;
            }
        };
        link.set_rekey_policy(self.config.rekey);
        self.server_key = credential.server_key();
        self.totals.handshakes += 1;
        self.first_exchange = None;
        self.keys = ClientKeys::Sealed(Box::new(link));
        self.handshake_advanced();
        match split_datagram(&reply.accept) {
            Some((PacketKind::Sealed, body)) => self.on_sealed(body),
            _ => self.totals.malformed += 1,
        }
        if self.is_connected() {
            self.totals.resumed_one_rtt += 1;
        }
        if matches!(self.state, ClientState::Connecting) {
            // The noise opened and the record after it did not yield an accept: the tail was
            // changed on the path. This link has no accept and never will; start over without
            // the resume.
            self.totals.resume_fallbacks += 1;
            self.restart_handshake();
        }
    }

    /// Whether this attempt starts with a resume flight: a credential, a link that may be sealed,
    /// a pinned key that is the credential's, a path that carries the padded flight, and no
    /// restart yet (a restart is a fresh nonce, and the flight is bound to its nonce).
    fn start_resume(&mut self) -> Option<Box<ResumeAttempt>> {
        let credential = self.config.resumption.clone()?;
        if !self.config.crypto.can_encrypt()
            || self.restarts > 0
            || self
                .config
                .server_key
                .is_some_and(|pin| credential.server_key() != Some(pin))
            || self.socket.max_datagram_size(self.server) < RESUME_INIT_BYTES
        {
            return None;
        }
        let hello = ResumeHello {
            flight: 0,
            name: self.config.name.clone(),
            role: self.config.role,
            build: self.config.build.clone(),
            join_data: self.join_data.clone(),
        };
        let flight = ResumeFlight::start(
            &credential,
            protocol_id::<G>(),
            self.client_nonce,
            CRYPTO_VERSION,
            hello,
        )
        .ok()?;
        self.totals.resume_inits += 1;
        Some(Box::new(ResumeAttempt {
            flight,
            credential,
            cookie: None,
            sends: 0,
            answered: false,
            refused: false,
        }))
    }

    /// The resume flight's datagram for this resend, and whether the full handshake's datagram
    /// goes out too. Before any answer the flight goes alone; after
    /// [`RESUME_INIT_UNANSWERED_SENDS`] sends without one the `ConnectRequest` goes with it, so a
    /// server that drops the resume kind unread (a build before wire 6) still answers
    /// (ADR-8858 A8). After a `Challenge` only the full handshake is sent.
    fn resume_datagram(&mut self) -> (Option<Vec<u8>>, bool) {
        if matches!(self.resume, ResumeStage::Idle) {
            self.resume = match self.challenge {
                None => self.start_resume().map_or(ResumeStage::Off, ResumeStage::Flying),
                Some(_) => ResumeStage::Off,
            };
        }
        let stamp = self.version_stamp();
        let nonce = self.client_nonce;
        let ResumeStage::Flying(attempt) = &mut self.resume else {
            return (None, true);
        };
        if attempt.refused || self.challenge.is_some() {
            return (None, true);
        }
        let datagram = ResumeInit {
            protocol_id: protocol_id::<G>(),
            client_nonce: nonce,
            crypto_version: CRYPTO_VERSION,
            cookie: attempt.cookie,
            ticket: *attempt.credential.ticket(),
            noise: attempt.flight.message().to_vec(),
        }
        .to_datagram_with_stamp(&stamp)
        .ok()
        .map(crate::presentation::advertise);
        let with_request = !attempt.answered && attempt.sends >= RESUME_INIT_UNANSWERED_SENDS;
        attempt.sends += 1;
        (datagram, with_request)
    }

    /// A sealed record. Nothing here acts on a byte before the tag verified.
    fn on_sealed(&mut self, body: &[u8]) {
        let Some(header) = SealedHeader::parse(body) else {
            self.totals.malformed += 1;
            return;
        };
        let ClientKeys::Sealed(link) = &mut self.keys else {
            return; // No keys yet (or any more): nothing can authenticate this.
        };
        let Some((kind, plain)) = self.totals.note_open(link.open(header)) else {
            return;
        };
        let connecting = matches!(self.state, ClientState::Connecting);
        match kind {
            SealedKind::Accept if connecting => match Accept::decode(&plain) {
                Ok(acc) if acc.client_nonce == self.client_nonce => self.on_accept(acc),
                _ => self.totals.malformed += 1,
            },
            SealedKind::Deny if connecting => match Deny::decode(&plain) {
                Ok(deny) if deny.client_nonce == self.client_nonce => self.on_deny(deny, None, None),
                _ => self.totals.malformed += 1,
            },
            SealedKind::Payload if self.is_connected() => {
                self.path.heard_primary(self.now_ms);
                self.deliver(&plain);
            }
            SealedKind::Disconnect if self.is_connected() => self.on_goodbye(plain.first().copied()),
            // A second `Accept` after a resend, or a packet that overtook the first one.
            SealedKind::Accept | SealedKind::Payload => {}
            _ => self.totals.malformed += 1,
        }
    }

    fn on_accept(&mut self, acc: Accept) {
        let sealed = self.is_sealed() || self.replay_sealed;
        // The accept is one more answered flight. The handshake's shortest round trip anchors
        // the clock (ADR-10096): the server reads its socket once a tick, so up to one tick of
        // each leg is its wait, not the path. Without it the estimate is the whole one-way delay
        // behind until the connection's first round trip comes back. A capture holds it in front
        // of the accept (ADR-10231): a replay runs no handshake, and without the round trip it
        // anchored a one-way delay of 0 and stamped its first inputs a tick lower than the run.
        self.note_handshake_leg();
        if let Some(rtt_ms) = self.handshake_rtt_ms {
            self.record(|| CaptureRecord::Handshake { rtt_ms });
        }
        self.record(|| CaptureRecord::Accept {
            sealed,
            datagram: acc.to_datagram(),
        });
        self.token = acc.session_token;
        self.ticket = acc.resume_ticket;
        self.class = acc.class;
        // The ticket is opaque here; the PSK is this link's own (never sent, ADR-8858 A7).
        self.resumption = match (&self.keys, acc.resumption) {
            (ClientKeys::Sealed(link), Some(ticket)) => {
                Some(ResumeCredential::new(ticket, *link.resume_psk(), self.server_key))
            }
            _ => None,
        };
        self.resume = ResumeStage::Off;
        self.input_startup = InputStartup::Waiting;
        self.tick_rate_hz = u32::from(acc.tick_rate_hz);
        self.conn = None;
        self.handshake_one_way_ms = self
            .handshake_rtt_ms
            .map_or(0.0, |rtt| ((rtt as f64 - self.tick_ms()) / 2.0).max(0.0));
        let mut clock = ClockFilter::new(self.tick_rate_hz);
        clock.on_sync(acc.server_tick, self.now_ms, self.clock_one_way_ms());
        self.clock = Some(clock);
        self.lead.reset();
        self.feedback = None;
        // A new session numbers its ticks afresh: nothing of the last one is resent.
        self.inputs = InputHistory::new(self.config.input_redundancy);
        self.uplink_trim = crate::tick::UplinkTrim::default();
        self.input_cadence = crate::tick::InputCadence::default();
        self.held_input = None;
        self.sent_bundles.clear();
        self.pending_input_bundle = None;
        self.last_input_ms = None;
        self.catchup_frame = false;
        self.last_input_resend_ms = None;
        self.stall_input_resends = 0;
        self.last_due_tick = None;
        self.due_epoch = 0;
        self.delivered_ticks = DeliveredTicks::default();
        self.ticks_redelivered = 0;
        self.last_heard_ms = self.now_ms;
        // The server dates the grace from admitting the peer, which follows the join this
        // attempt sent: anchoring here at that send keeps this end's grace inside the server's,
        // however long the accept waited unread (ADR-11739). A replay sent no join.
        self.joined_ms = self.join_sent_ms.take().unwrap_or(self.now_ms);
        self.started = false;
        self.interrupted = false;
        self.quality = QualityTracker::default();
        self.next_clock_ms = None;
        self.pending_clock = None;
        self.server_stamps = false;
        self.compress_accepted = false;
        let mut conn = Connection::new(self.config.link.clone());
        conn.set_tick_rate(self.tick_rate_hz);
        conn.begin_delivery_measurement();
        conn.limit_packet_bytes(self.socket.max_datagram_size(self.server), self.header_bytes());
        conn.set_peer_pacing(self.pacing);
        self.conn = Some(conn);
        let peer = PeerId(u32::from(acc.peer_id));
        self.state = ClientState::Connected { peer };
        tracing::info!(target: "regia_net", server = %self.server, %peer, "client connected");
        self.events.push_back(ClientEvent::Connected {
            peer,
            tick_rate_hz: self.tick_rate_hz,
        });
    }

    fn on_payload(&mut self, body: &[u8]) {
        if body.get(..4) != Some(&self.token.to_le_bytes()[..]) {
            self.totals.malformed += 1;
            return;
        }
        self.path.heard_primary(self.now_ms);
        self.deliver(&body[4..]);
    }

    /// Hands one authenticated (or plain, on a plain link) packet body to the connection.
    fn deliver(&mut self, packet: &[u8]) {
        self.record(|| CaptureRecord::Packet {
            bytes: packet.to_vec(),
        });
        let now = self.now_ms;
        let received = {
            let Some(conn) = self.conn.as_mut() else {
                return;
            };
            conn.receive(packet, now).map(|()| {
                let mut messages = Vec::new();
                while let Some(m) = conn.next_message() {
                    messages.push(m);
                }
                messages
            })
        };
        let messages = match received {
            Ok(messages) => messages,
            Err(e) => {
                self.totals.malformed += 1;
                // A failed link (an over-long field, or a reassembly cap or stall: spec 120
                // § 5.2) can never deliver again.
                let failed = self.conn.as_ref().and_then(|c| c.failure());
                if failed.is_some() || matches!(e, WireError::TooLong { .. }) {
                    if let Some(failure) = failed {
                        tracing::info!(target: "regia_net", failure = failure.as_str(), error = %e, "server link failed");
                    }
                    self.fail_protocol();
                }
                return;
            }
        };
        self.last_heard_ms = now;
        // Restored only on proof that the server hears this client too: a server whose packets
        // arrive while the client's do not is still an interrupted link (ADR-7995).
        if self.interrupted && self.conn.as_ref().is_some_and(|c| c.peer_hears_us(now)) {
            self.interrupted = false;
            if let Some(conn) = self.conn.as_mut() {
                conn.set_interrupted(false, now);
            }
            self.events.push_back(ClientEvent::PeerRestored);
            if let Some(change) = self.quality.set_interrupted(false, now) {
                self.push_quality(change);
            }
        }
        for (channel, bytes) in messages {
            let count = if channel.is_reliable() {
                &mut self.reliable_this_receive
            } else {
                &mut self.unreliable_this_receive
            };
            *count += 1;
            if *count > MAX_MESSAGES_PER_RECEIVE {
                self.totals.inbound_dropped += 1;
                if channel.is_reliable() {
                    // A reliable message cannot be dropped.
                    self.fail_protocol();
                    return;
                }
                continue;
            }
            let mut r = WireReader::new(&bytes);
            let failed = match r.u8() {
                Ok(crate::presentation::LANE_PRESENTATION) if channel == crate::presentation::CONTROL => {
                    match r.u32().and_then(|id| r.finish().map(|()| id)) {
                        Ok(id) => {
                            self.presentation_offer = Some(id);
                            None
                        }
                        Err(error) => Some(error),
                    }
                }
                Ok(LANE_GAME) => match G::Message::decode(&mut r).and_then(|m| r.finish().map(|()| m)) {
                    Ok(message) => {
                        self.started = true;
                        self.events.push_back(ClientEvent::Message { channel, message });
                        None
                    }
                    Err(e) => Some(e),
                },
                // Reliable only, like the messages the server compresses (ADR-16964).
                Ok(LANE_GAME_COMPRESSED) if channel.is_reliable() => {
                    match self.decode_compressed(bytes.get(1..).unwrap_or_default()) {
                        Ok(message) => {
                            self.started = true;
                            self.events.push_back(ClientEvent::Message { channel, message });
                            None
                        }
                        Err(e) => Some(e),
                    }
                }
                Ok(LANE_TICK_SYNC) => match r.u64() {
                    Ok(tick) => {
                        // The server's clock stamp after the tick (ADR-8182). A server that sends
                        // none (an older build) gets no clock stamps back (ADR-8889).
                        let mut timeline = None;
                        let mut offer = None;
                        let mut sent_stamp = None;
                        if let Ok(sent_ms) = r.u32() {
                            self.quality.on_stamp(sent_ms, now);
                            self.server_stamps = true;
                            sent_stamp = Some(sent_ms);
                            // The tick timeline, sent once the server has skipped ticks
                            // (ADR-14597).
                            timeline = r.u8().ok();
                            offer = r.u8().ok();
                            #[cfg(test)]
                            if self.legacy_tick_sync {
                                timeline = None;
                                offer = None;
                            }
                            // Before the first skip the offer rides behind a zero that stands for
                            // "no timeline yet".
                            if offer.is_some() && timeline == Some(0) && self.tick_timeline.is_none() {
                                timeline = None;
                            }
                        }
                        if offer == Some(COMPRESSED_PAYLOAD_VERSION) {
                            self.accept_compression();
                        }
                        self.on_tick_sync_with_stamp(tick, timeline, sent_stamp, now);
                        None
                    }
                    Err(e) => Some(e),
                },
                Ok(LANE_LINK_FEEDBACK) => {
                    match LinkFeedback::decode(&mut r).and_then(|f| r.finish().map(|()| f)) {
                        Ok(fb) => {
                            self.on_feedback(fb, now);
                            None
                        }
                        Err(e) => Some(e),
                    }
                }
                Ok(_) => Some(WireError::Invalid("unknown lane")),
                Err(e) => Some(e),
            };
            let Some(error) = failed else {
                continue;
            };
            self.totals.malformed += 1;
            if channel.is_reliable() {
                // The reliable stream is ordered and every message on it counts: skipping one would
                // leave this client silently out of step with the server, so the link ends with a
                // protocol error instead (spec 120 § 11.2, ADR-7984). An unreliable message is
                // allowed to go missing: it is dropped and counted.
                tracing::warn!(target: "regia_net", server = %self.server, %error, "reliable message did not decode");
                self.fail_protocol();
                return;
            }
            tracing::debug!(target: "regia_net", server = %self.server, %error, "unreliable message dropped");
        }
    }

    /// Reports the first visible frame after a custom loading screen clears. Pass the level
    /// instance saved at load start (1 for the first level). Safe to call before the server
    /// asks. The next flush with a matching offer queues one reliable control message, retrying
    /// on backpressure. A server without presentation support receives no additional message.
    pub fn presentation_ready(&mut self, travel_id: u32) -> Result<(), SendError> {
        if !self.is_connected() {
            return Err(SendError::NotConnected);
        }
        if !self.presented_levels.contains(&Some(travel_id)) {
            self.presented_levels = [Some(travel_id), self.presented_levels[0]];
        }
        Ok(())
    }

    fn flush_presentation(&mut self) {
        let Some(id) = self.presentation_offer else {
            return;
        };
        let header = self.header_bytes();
        if self.presented_levels.contains(&Some(id))
            && let Some(conn) = self.conn.as_mut()
            && conn
                .send(
                    crate::presentation::CONTROL,
                    crate::presentation::packet(id),
                    header,
                )
                .is_ok()
        {
            // One reliable invitation per level. Consuming it makes repeated calls harmless.
            self.presentation_offer = None;
        }
    }

    /// Tells the server once per connection that this client decodes compressed messages
    /// (ADR-16964). A full send queue is tried again at the next tick sync.
    fn accept_compression(&mut self) {
        if self.compress_accepted {
            return;
        }
        let header_bytes = self.header_bytes();
        if let Some(conn) = self.conn.as_mut() {
            let frame = vec![LANE_COMPRESS_ACCEPT, COMPRESSED_PAYLOAD_VERSION];
            self.compress_accepted = conn.send(Channel::GAME_RPC, frame, header_bytes).is_ok();
        }
    }

    /// The game message of a compressed frame (without its lane byte), within the link's largest
    /// reliable message and what is left of [`MAX_DECOMPRESSED_BYTES_PER_RECEIVE`].
    fn decode_compressed(&mut self, frame: &[u8]) -> Result<G::Message, WireError> {
        let largest = self
            .conn
            .as_ref()
            .map_or(0, |conn| conn.config().max_reliable_message_bytes);
        let left = MAX_DECOMPRESSED_BYTES_PER_RECEIVE.saturating_sub(self.decompressed_this_receive);
        let raw = decompress_payload(frame, largest.min(left))
            .map_err(|_| WireError::Invalid("compressed payload"))?;
        self.decompressed_this_receive += raw.len();
        let mut r = WireReader::new(&raw);
        let message = G::Message::decode(&mut r)?;
        r.finish()?;
        Ok(message)
    }

    /// Ends the link with [`DisconnectReason::ProtocolError`] and tells the server, so its slot is
    /// freed at once rather than at the timeout.
    fn fail_protocol(&mut self) {
        self.send_goodbye();
        self.end(ClientEnd::Disconnected(DisconnectReason::ProtocolError));
    }

    fn push_quality(&mut self, change: GradeChange) {
        tracing::debug!(target: "regia_net", from = %change.from, to = %change.to, "link quality changed");
        self.events.push_back(ClientEvent::QualityChanged {
            from: change.from,
            to: change.to,
        });
    }

    /// The quality of the link to the server while connected (spec 120 § 13.1, ADR-8182):
    /// round-trip percentiles, one-way jitter, loss on both directions (the upstream loss as the
    /// server measured it in `loss_in`), input lateness and the grade.
    pub fn quality(&self) -> Option<PeerQuality> {
        self.is_connected().then(|| self.quality.quality())
    }

    /// Takes the server's input feedback: adopts its input buffer, steers the lead and reports a
    /// late spell (ADR-8077).
    fn on_feedback(&mut self, fb: LinkFeedback, now: u64) {
        self.server_input_buffer_ticks = fb.input_buffer_ticks as usize;
        let fallback = self.initial_input_lead();
        let max_lead = self.max_input_lead();
        let tick_ms = self.tick_ms();
        let estimate = self.estimated_server_tick(now) as f64;
        let local = now as f64 / tick_ms;
        let window_ticks = (FEEDBACK_WINDOW_MS as f64 / tick_ms).ceil() as u64;
        let regime = self
            .clock
            .as_ref()
            .map_or_else(RateRegime::default, |c| RateRegime {
                slowed: c.rate_slowed(),
                epoch: c.rate_epoch(),
            });
        let late = self.lead.on_feedback_with_rate(
            &fb,
            |lead| estimate + f64::from(lead) - local,
            LeadFeedbackArgs {
                now_ms: now,
                fallback,
                window_ticks,
                max_lead,
                regime,
            },
        );
        // Unacked-only redundancy (spec 120 § 6.1 item 1, ADR-8312): inputs up to the newest
        // contiguous tick arrived or no longer matter, and are never sent again.
        if let Some(tick) = fb.newest_contiguous_tick {
            self.inputs.ack_through(tick);
        }
        self.feedback = Some(fb);
        if let Some(margin_p5) = late {
            self.late_spells += 1;
            tracing::debug!(target: "regia_net", margin_p5, lead = self.input_lead_ticks(), "inputs late");
            self.events.push_back(ClientEvent::InputsLate { margin_p5 });
        }
    }

    /// Sends handshake packets while connecting, or every due packet once connected, and
    /// releases conditioner-held datagrams.
    pub fn flush(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("regia_net::client_flush").entered();
        self.now_ms = self.now_ms.max(now_ms);
        let now = self.now_ms;
        self.record(|| CaptureRecord::Flush { at_ms: now });
        self.flush_presentation();
        match self.state {
            ClientState::Connecting if self.replay.is_some() => {}
            ClientState::Connecting => {
                if self.handshake_is_stale(now) {
                    self.restart_handshake();
                }
                let due = self
                    .last_handshake_ms
                    .is_none_or(|t| now.saturating_sub(t) >= self.config.handshake_resend_ms);
                if due {
                    self.last_handshake_ms = Some(now);
                    self.flight_sent_ms.get_or_insert(now);
                    if self.challenge.is_none() {
                        self.attempt_sent_ms.get_or_insert(now);
                    } else if matches!(self.keys, ClientKeys::Exchanging(_)) {
                        self.key_init_sent_ms.get_or_insert(now);
                    }
                    let (resume, full) = self.resume_datagram();
                    if let Some(datagram) = resume {
                        self.join_sent_ms.get_or_insert(now);
                        self.emit(datagram);
                    }
                    if full && let Some(datagram) = self.handshake_datagram() {
                        // A challenge answered outside a key exchange carries the join token.
                        if self.challenge.is_some() && !matches!(self.keys, ClientKeys::Exchanging(_)) {
                            self.join_sent_ms.get_or_insert(now);
                        }
                        self.emit(datagram);
                    }
                    // The server answers whichever share it stored; keep asking for both.
                    if matches!(self.keys, ClientKeys::Exchanging(_))
                        && let Some((first, handshake)) = self.first_exchange.as_ref()
                    {
                        let datagram = KeyInit {
                            client_nonce: self.client_nonce,
                            cookie: first.cookie,
                            version: first.crypto_version,
                            noise: *handshake.message(),
                        }
                        .to_datagram();
                        self.emit(datagram);
                    }
                }
            }
            ClientState::Connected { .. } => {
                self.release_held_input(now);
                let header_bytes = self.header_bytes();
                if let Some(conn) = self.conn.as_mut() {
                    conn.limit_packet_bytes(self.socket.max_datagram_size(self.server), header_bytes);
                    // The clock stamp for the server's upstream jitter (ADR-8182), essential so it
                    // rides the next packet; an unsent one is replaced. Only to a server that
                    // stamps its tick syncs (ADR-8889). A due stamp is queued in a flush that sends
                    // a datagram anyway (the tick's input or acknowledgment, ADR-10200): queued in
                    // a flush between ticks it left in a datagram of its own, about three a second
                    // more at 300 fps than at 30 (spec 120 § 4.5 A1). After `CLOCK_RIDE_WAIT_MS`
                    // it leaves on its own.
                    let rides = conn.sends_anyway(now)
                        || self
                            .next_clock_ms
                            .is_some_and(|t| now >= t.saturating_add(CLOCK_RIDE_WAIT_MS));
                    if self.server_stamps && rides && self.next_clock_ms.is_none_or(|t| now >= t) {
                        self.next_clock_ms = Some(now + QUALITY_SAMPLE_MS);
                        if let Some(id) = self.pending_clock.take() {
                            conn.cancel_essential(id);
                        }
                        let mut w = WireWriter::with_capacity(5);
                        w.u8(LANE_CLOCK);
                        w.u32(now as u32);
                        self.pending_clock = conn.queue_unreliable(w.finish(), header_bytes, true).ok();
                    }
                    let reserved = [0; SEALED_RESERVED_HEADER_BYTES];
                    let plain_header = connected_header(PacketKind::Payload, self.token);
                    // A replay of a sealed link cuts its packets at the sealed header size, as the
                    // capture's were (ADR-8221).
                    let header: &[u8] = if matches!(self.keys, ClientKeys::Sealed(_)) || self.replay_sealed {
                        &reserved
                    } else {
                        &plain_header
                    };
                    let replaying = self.replay.is_some();
                    let replay_sealed = self.replay_sealed;
                    let path = &mut self.path;
                    conn.poll_transmit(now, header, |packet| {
                        if replaying {
                            // A replay sends nothing: the same packets as the capture's, counted.
                            if replay_sealed {
                                self.totals.sealed_out += 1;
                            }
                            self.totals.datagrams_out += 1;
                            return Ok(());
                        }
                        let bytes = if let ClientKeys::Sealed(link) = &mut self.keys {
                            match link.seal(SealedKind::Payload, &packet[SEALED_RESERVED_HEADER_BYTES..]) {
                                Ok(bytes) => {
                                    self.totals.sealed_out += 1;
                                    bytes
                                }
                                Err(error) => {
                                    tracing::warn!(target: "regia_net", %error, "seal failed");
                                    // No transmission. Keep queued work and the packet sequence.
                                    return Err(crate::socket::TxRefused::TooLarge(
                                        self.socket.max_datagram_size(self.server),
                                    ));
                                }
                            }
                        } else {
                            packet
                        };
                        // The validated path went silent while a candidate sends: a copy goes
                        // there too, within three times what it sent (ADR-8422).
                        let mirror = path.mirror_target(bytes.len()).map(|to| (to, bytes.clone()));
                        crate::socket::transmit_packet(
                            &mut self.socket,
                            &mut self.conditioner,
                            &mut self.totals,
                            bytes,
                            self.server,
                            now,
                        )?;
                        if let Some((to, copy)) = mirror {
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
                    if self.pending_clock.is_some_and(|id| conn.was_packed(id)) {
                        self.pending_clock = None;
                    }
                }
            }
            ClientState::Ended(_) => self.drive_probe(now),
        }
        for (bytes, dest) in self.conditioner.release_due(now) {
            self.write_socket(&bytes, dest);
        }
    }

    fn join_token(&self, password_proof: [u8; 32]) -> JoinToken {
        JoinToken {
            name: self.config.name.clone(),
            role: self.config.role,
            build: self.config.build.clone(),
            password_proof,
            join_data: self.join_data.clone(),
            resume: self.config.resume,
        }
    }

    /// The next handshake datagram: where the exchange stands decides which one.
    /// Whether the server may have forgotten the state the next handshake packet relies on: the
    /// cookie (minted after this attempt's first request) or the half-open key exchange (created
    /// after the first key init). A stall longer than the stall credit lets a reply wait in the
    /// socket past that age. True only while a restart is left (ADR-4929).
    fn handshake_is_stale(&self, now: u64) -> bool {
        let anchor = match (&self.keys, self.challenge.is_some()) {
            (_, false) => None,
            (ClientKeys::Sealed(_), true) => self.key_init_sent_ms,
            (_, true) => self.attempt_sent_ms,
        };
        self.restarts < MAX_HANDSHAKE_RESTARTS
            && anchor.is_some_and(|sent| now.saturating_sub(sent) >= HANDSHAKE_REFRESH_MS)
    }

    /// Starts the handshake over as a new attempt (ADR-4929): a fresh nonce (the server refuses a
    /// second key share on one nonce), no challenge, no keys. Late answers to the old attempt no
    /// longer match its nonce. A stale-state restart treats its next challenge as first progress;
    /// a challenge-race caller preserves the existing deadline (ADR-7946).
    fn restart_handshake(&mut self) {
        self.restarts += 1;
        tracing::info!(
            target: "regia_net",
            server = %self.server,
            restart = self.restarts,
            "starting a fresh handshake attempt"
        );
        self.client_nonce = fresh_nonce();
        // A flight is bound to its nonce: the fresh attempt runs the full handshake.
        self.resume = ResumeStage::Off;
        self.presentation_capable = false;
        self.challenge = None;
        self.challenge_replaced = false;
        self.first_exchange = None;
        self.preserve_challenge_deadline = false;
        self.keys = ClientKeys::Plain;
        self.server_key = None;
        self.attempt_sent_ms = None;
        self.key_init_sent_ms = None;
        self.last_handshake_ms = None;
        self.flight_sent_ms = None;
        self.join_sent_ms = None;
    }

    fn handshake_datagram(&mut self) -> Option<Vec<u8>> {
        let Some(ch) = self.challenge else {
            return Some(crate::presentation::advertise(
                ConnectRequest {
                    protocol_id: protocol_id::<G>(),
                    client_nonce: self.client_nonce,
                    crypto_version: if self.config.crypto.can_encrypt() {
                        CRYPTO_VERSION
                    } else {
                        PLAIN_VERSION
                    },
                    crypto_required: self.crypto_required(),
                }
                .to_datagram_extended(&self.version_stamp(), &self.version_extension()),
            ));
        };
        let password = self.config.password.as_deref();
        match &self.keys {
            ClientKeys::Plain => {
                let proof = match (password, ch.password) {
                    (Some(pw), Some(p)) => prove(pw, &p.salt, &p.nonce),
                    _ => [0; 32],
                };
                ChallengeResponse {
                    client_nonce: self.client_nonce,
                    cookie: ch.cookie,
                    token: self.join_token(proof),
                }
                .to_datagram()
                .ok()
                .map(|mut packet| {
                    if self.presentation_capable {
                        packet.extend_from_slice(&crate::presentation::MARKER);
                    }
                    packet
                })
            }
            ClientKeys::Exchanging(handshake) => Some(
                KeyInit {
                    client_nonce: self.client_nonce,
                    cookie: ch.cookie,
                    version: ch.crypto_version,
                    noise: *handshake.message(),
                }
                .to_datagram(),
            ),
            ClientKeys::Sealed(link) => {
                let proof = match (password, ch.password) {
                    (Some(pw), Some(p)) => {
                        let nonce = crypto::bind_password_nonce(&p.nonce, link.handshake_hash());
                        prove(pw, &p.salt, &nonce)
                    }
                    _ => [0; 32],
                };
                let token = self.join_token(proof);
                let mut w = WireWriter::new();
                token.encode(&mut w).ok()?;
                if self.presentation_capable {
                    w.raw(&crate::presentation::MARKER);
                }
                let body = w.finish();
                let ClientKeys::Sealed(link) = &mut self.keys else {
                    return None;
                };
                let bytes = link.seal(SealedKind::Join, &body).ok()?;
                self.totals.sealed_out += 1;
                Some(bytes)
            }
        }
    }

    /// [`NetClient::receive`] then [`NetClient::flush`].
    pub fn update(&mut self, now_ms: u64) {
        self.receive(now_ms);
        self.flush(now_ms);
    }

    /// Frame-independent network I/O pump step using [`crate::io_pump::IoPumpConfig::default`]
    /// (ADR-17190): drains incoming datagrams, advances reliable stream credit consumption,
    /// resends unacknowledged inputs during render stalls (bounded), and flushes transport ACKs
    /// and `MAX_STREAM_DATA` credits without waiting for the render loop.
    pub fn pump_io(&mut self, now_ms: u64) {
        self.pump_io_with(now_ms, crate::io_pump::IoPumpConfig::default());
    }

    /// [`Self::pump_io`] with an explicit [`crate::io_pump::IoPumpConfig`].
    pub fn pump_io_with(&mut self, now_ms: u64, config: crate::io_pump::IoPumpConfig) {
        self.receive(now_ms);
        // The client's clock never runs backward, so it can stand ahead of the caller's.
        let now_ms = self.now_ms;
        self.pump_stall_input_resend(now_ms, config.max_stall_input_resends);
        self.flush(now_ms);
    }

    /// The client's clock: the newest time any call passed.
    pub(crate) fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Resends the latest unacknowledged input bundle during a render-frame stall when no newer
    /// input has arrived from the game loop, bounded to `max_resends` copies (ADR-17190).
    fn pump_stall_input_resend(&mut self, now_ms: u64, max_resends: u32) {
        if !self.is_connected() || self.replay.is_some() || max_resends == 0 {
            return;
        }
        self.note_delivered_inputs();
        let Some(newest) = self.inputs.newest_tick() else {
            return;
        };
        if self.stall_input_resends >= max_resends {
            return;
        }
        let resend_interval = (self.tick_ms().ceil() as u64).max(20);
        let since_fresh = self.last_input_ms.map_or(0, |t| now_ms.saturating_sub(t));
        let since_resend = self
            .last_input_resend_ms
            .map_or(u64::MAX, |t| now_ms.saturating_sub(t));
        if since_fresh < resend_interval || since_resend < resend_interval {
            return;
        }
        let header_bytes = self.header_bytes();
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if self
            .pending_input_bundle
            .is_some_and(|(id, _, _, _)| conn.is_essential_queued(id))
        {
            return;
        }
        let budget = input_bundle_budget(conn, header_bytes);
        let copies = self.input_copies.max(1);
        let bundles = self.inputs.plan_bundles(budget, 1, copies);
        let Some(bundle) = bundles.first() else {
            return;
        };
        if bundle.last_tick() != Some(newest) {
            return;
        }
        let bytes = encode_bundle(bundle);
        if let Ok(id) = conn.queue_unreliable(bytes, header_bytes, true) {
            self.pending_input_bundle = bundle
                .last_tick()
                .map(|last| (id, bundle.first_tick, last, now_ms));
            self.inputs.note_queued(bundle);
            note_bundle(&mut self.sent_bundles, id, Some(bundle));
            self.last_input_resend_ms = Some(now_ms);
            self.stall_input_resends = self.stall_input_resends.saturating_add(1);
            self.input_resends_total = self.input_resends_total.saturating_add(1);
        }
    }

    /// Stale unsent input bundles replaced during multi-substep catch-up bursts (ADR-17190).
    #[must_use]
    pub fn catchup_inputs_coalesced(&self) -> u64 {
        self.catchup_inputs_coalesced
    }

    /// Redundant input bundles resent by [`Self::pump_io`] during render stalls (ADR-17190).
    #[must_use]
    pub fn input_resends(&self) -> u64 {
        self.input_resends_total
    }

    // Session envelopes are not game traffic until their owning lifecycle reaches InGame.
    // The session drivers (`NetSession` and `session::driver`) call it.
    pub(crate) fn set_started(&mut self, started: bool) {
        self.started = started;
    }

    /// Timestamp of the last validated connection datagram on this client's clock.
    pub fn last_heard_ms(&self) -> u64 {
        self.last_heard_ms
    }

    /// The `net.status` view of this client.
    pub fn status(&self) -> NetStatus {
        let state = match &self.state {
            ClientState::Connecting => "connecting".to_owned(),
            ClientState::Connected { .. } => "connected".to_owned(),
            ClientState::Ended(end) => format!("disconnected:{}", end.as_str()),
        };
        NetStatus {
            role: "client".into(),
            password_required: None,
            interrupted: self.is_connected() && self.interrupted,
            state,
            local_addr: self.socket.local_addr().ok().map(|a| a.to_string()),
            remote_addr: Some(self.server.to_string()),
            peer_id: self.peer_id().map(|p| p.0),
            tick: self.estimated_server_tick(self.now_ms),
            tick_rate_hz: self.tick_rate_hz,
            peer_count: usize::from(self.is_connected()),
            max_peers: 1,
            conditioner: self.conditioner.config().clone(),
            conditioner_stats: self.conditioner.stats(),
            totals: self.totals,
            link: self.conn.as_ref().map(Connection::stats),
            crypto: CryptoStatus {
                mode: self.config.crypto.as_str().into(),
                suite: NOISE_PATTERN.into(),
                server_key: self.server_key.map(|k| k.to_string()),
                pinned: self.config.server_key.is_some(),
                sealed: self.is_sealed(),
                sealed_peers: usize::from(self.is_sealed() && self.is_connected()),
                rekeys: match &self.keys {
                    ClientKeys::Sealed(link) => link.rekeys(),
                    _ => 0,
                },
            },
            version_mismatch: self.version_mismatch.clone(),
            refusal: self.refusal,
            input_timing: self.input_timing(),
            reconnect: None,
            streams: self
                .conn
                .as_ref()
                .map_or_else(Vec::new, Connection::stream_statuses),
            socket: self.socket.socket_report(),
            resume_refusals: std::collections::BTreeMap::new(),
            quality: self.quality(),
            spectators: None,
            password_backoff: None,
            tick_timeline: self.tick_timeline,
            local_seat: None,
            tables: None,
            flush_budget: None,
            payload_compression: None,
        }
    }

    /// Publishes this client into the agent bridge under `label` and applies a pending
    /// `net.conditioner_set` request for it.
    pub fn publish(&mut self, label: &str, state: &mut NetAgentState) {
        if let Some(config) = state.take_conditioner_for(label) {
            tracing::info!(target: "regia_net", label, "conditioner changed by the agent");
            self.set_conditioner(config);
        }
        state.publish(
            label,
            EndpointReport {
                status: self.status(),
                peers: Vec::new(),
                rejections: Vec::new(),
            },
        );
        let peers = if self.is_connected() {
            vec![crate::status::PeerSilence {
                peer: PeerId::SERVER,
                timeout: self.server_timeout,
                effective: self.silence_policy(),
            }]
        } else {
            Vec::new()
        };
        state.publish_peer_silence(label, peers);
    }

    /// Queues a hand-made message, lane byte included.
    #[cfg(test)]
    pub(crate) fn testing_send_frame(&mut self, channel: Channel, frame: Vec<u8>) {
        let header_bytes = self.header_bytes();
        let conn = self.conn.as_mut().expect("connected");
        conn.send(channel, frame, header_bytes).expect("queued");
    }

    /// Seals `body` as one session record whose kind byte is `kind`.
    ///
    /// Tests only. `kind` may be a byte [`SealedKind`] does not name, so a test can send an
    /// authenticated record the receiver cannot classify. Production sends go through
    /// [`SecureLink::seal`], which takes a [`SealedKind`].
    #[cfg(test)]
    pub(crate) fn testing_seal_kind(&mut self, kind: u8, body: &[u8]) -> Result<Vec<u8>, CryptoError> {
        match &mut self.keys {
            ClientKeys::Sealed(link) => link.seal_raw_kind(kind, body),
            _ => Err(CryptoError::Unavailable),
        }
    }
}

/// Bytes an input bundle may take in one datagram of `conn` behind `header_bytes`: the largest
/// unreliable message less the lane byte (ADR-7896).
fn input_bundle_budget(conn: &Connection, header_bytes: usize) -> usize {
    conn.max_unreliable_bytes(header_bytes).saturating_sub(1)
}

/// The input bundles a client remembers in flight at most (ADR-11160 (3)): two seconds of one
/// send per tick, four bundles each.
pub const MAX_BUNDLES_IN_FLIGHT: usize = 256;

/// Remembers bundle `bundle` sent as essential message `id` (ADR-11160 (3)).
fn note_bundle<I>(sent: &mut VecDeque<(u64, u64, u64)>, id: u64, bundle: Option<&InputBundle<I>>) {
    let Some(bundle) = bundle else {
        return;
    };
    let Some(n) = bundle.inputs.len().checked_sub(1) else {
        return;
    };
    let last = bundle.first_tick.saturating_add(n as u64);
    if sent.len() >= MAX_BUNDLES_IN_FLIGHT {
        sent.pop_front();
    }
    sent.push_back((id, bundle.first_tick, last));
}

/// `LANE_INPUT | bundle`.
fn encode_bundle<I: NetCodec>(bundle: &InputBundle<I>) -> Vec<u8> {
    let mut w = WireWriter::new();
    w.u8(LANE_INPUT);
    bundle.encode(&mut w);
    w.finish()
}

/// A random handshake nonce.
/// The end a replay takes for a captured end code while connecting (the handshake's local ends;
/// a refusal travels as a captured deny instead). An unknown code ends as a connect timeout.
fn replayed_end(code: &str) -> ClientEnd {
    match code {
        "closed" => ClientEnd::Closed,
        "encryption_unavailable" => ClientEnd::EncryptionUnavailable,
        "server_key_mismatch" => ClientEnd::ServerKeyMismatch,
        "crypto_version_mismatch" => ClientEnd::Denied {
            reason: DenyReason::CryptoVersionMismatch,
            detail: String::new(),
        },
        _ => ClientEnd::ConnectTimeout,
    }
}

fn fresh_nonce() -> u64 {
    let secret = fresh_secret();
    let mut nonce = [0u8; 8];
    nonce.copy_from_slice(&secret[..8]);
    u64::from_le_bytes(nonce)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ClockGame;
    impl NetGame for ClockGame {
        type Message = u8;
        type Input = u8;
        type JoinData = ();
        const GAME_ID: &'static str = "regia.clock_test";
        const PROTOCOL_VERSION: u32 = 1;
    }

    fn clock_client(conn: Connection, rate: u32) -> NetClient<ClockGame, crate::socket::LoopbackSocket> {
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client =
            NetClient::connect(net.bind(addr).expect("bind"), addr, ClientConfig::default(), &())
                .expect("join");
        client.conn = Some(conn);
        client.tick_rate_hz = rate;
        let mut clock = ClockFilter::new(rate);
        let one_way = client.clock_one_way_ms();
        clock.on_sync(100, 20_000, one_way);
        client.clock = Some(clock);
        client
    }

    /// The tick estimate follows what the server says, up to the largest tick there is. The due
    /// range then saturates instead of overflowing.
    #[test]
    fn due_input_ticks_saturate_at_the_last_tick() {
        for resume in [u64::MAX, u64::MAX - 1, u64::MAX - 3] {
            let mut client = clock_client(Connection::new(LinkConfig::default()), 60);
            client.state = ClientState::Connected { peer: PeerId(1) };
            client.reanchor_clock(resume, 20_000);
            for now in [20_000, 20_100, 30_000] {
                let ticks = client.due_input_ticks(now);
                assert!(ticks.end - ticks.start <= 700, "{ticks:?}");
            }
        }
    }

    /// The background pump runs on its own clock, which starts at zero whatever the game's clock
    /// says. It still resends an unacknowledged input while the game stalls.
    #[test]
    fn the_io_thread_resends_inputs_of_a_client_whose_clock_is_ahead() {
        let mut client = clock_client(Connection::new(LinkConfig::default()), 60);
        client.state = ClientState::Connected { peer: PeerId(1) };
        client.last_heard_ms = 30_000;
        // Nobody answers there, so the input stays unacknowledged.
        client.server = SocketAddr::from(([127, 0, 0, 1], 7001));
        client.update(30_000);
        client.send_input(1_000, 7).expect("queued");
        client.flush(30_000);
        let handle = crate::io_pump::ClientIoHandle::spawn(
            client,
            crate::io_pump::IoPumpConfig {
                interval_ms: 5,
                ..Default::default()
            },
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while handle.with_client(|c| c.input_resends()) == 0 {
            assert!(std::time::Instant::now() < deadline, "no resend during the stall");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let ahead = handle.with_client(|c| c.now_ms);
        assert!(
            (30_000..36_000).contains(&ahead),
            "the client clock ran on: {ahead}"
        );
    }

    fn first_round_trip(ack_ms: u64) -> (Connection, Connection) {
        let mut conn = Connection::new(LinkConfig::default());
        let mut remote = Connection::new(LinkConfig::default());
        // The outbound leg takes 30 ms. Only the ACK's return delay varies.
        let first = conn.poll(0, &[]);
        remote
            .receive(first.first().expect("packet"), 30)
            .expect("packet");
        let ack = remote.poll(30, &[]);
        conn.receive(ack.first().expect("ack"), ack_ms).expect("ack");
        (conn, remote)
    }

    /// ADR-11505 (thin-bloat): at the connect the first acknowledgment came back through a full
    /// downlink queue, so the minimum round trip had itself waited. A standing uplink queue then
    /// came off the round trip only down to that minimum, and the clock ran half of it ahead.
    /// The handshake's round trip bounds the floor.
    #[test]
    fn a_queued_minimum_round_trip_does_not_floor_the_clock_one_way() {
        let (mut conn, mut remote) = first_round_trip(1_450);
        // The next waits 1.9 s in the uplink queue; its acknowledgment comes straight back.
        conn.send(Channel::Unreliable, vec![1; 20], 0).expect("queued");
        let second = conn.poll(1_000, &[]);
        remote
            .receive(second.first().expect("packet"), 2_930)
            .expect("packet");
        let ack = remote.poll(2_930, &[]);
        conn.receive(ack.first().expect("ack"), 2_960).expect("ack");
        let stats = conn.stats();
        assert!(stats.min_rtt_ms > 1_400.0, "{stats:?}");
        assert!(conn.out_queue_ms() > 1_800.0, "{}", conn.out_queue_ms());
        let mut client = clock_client(conn, 30);
        client.handshake_one_way_ms = 30.0;
        let one_way = client.clock_one_way_ms();
        // Without the bound: half the queued minimum, over 700 ms.
        assert!(one_way < 100.0, "{one_way} ms one way");
    }

    fn input_bundle_ranges(conn: Connection, now_ms: u64) -> Vec<(u64, u64)> {
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client = NetClient::<HeldGame, _>::connect(
            net.bind(addr).expect("bind"),
            addr,
            ClientConfig::default(),
            &(),
        )
        .expect("client");
        client.conn = Some(conn);
        client.tick_rate_hz = 30;
        client.handshake_one_way_ms = 30.0;
        for (tick, bytes) in [(0, 700), (1, 2), (2, 2), (3, 2)] {
            client.now_ms = now_ms + tick * 33;
            client.send_input(tick, vec![0; bytes]).expect("queued input");
        }
        client
            .sent_bundles
            .iter()
            .map(|&(_, first, last)| (first, last))
            .collect()
    }

    #[test]
    fn a_queued_first_ack_does_not_restart_large_input_redundancy() {
        let (conn, _) = first_round_trip(1_450);
        assert!(conn.stats().min_rtt_ms > 1_400.0);
        assert_eq!(conn.out_queue_ms(), 0.0);
        assert_eq!(conn.path_capacity_bytes_per_second(1_450), None);
        assert_eq!(
            input_bundle_ranges(conn, 1_450),
            [(0, 0), (0, 1), (1, 2), (1, 3)],
            "the 700-byte input needs two copies and the small inputs keep their redundancy"
        );
    }

    #[test]
    fn unanswered_inputs_keep_their_redundancy_until_feedback_is_overdue() {
        let unmeasured = || Connection::new(LinkConfig::default());
        assert_eq!(
            input_bundle_ranges(unmeasured(), 0),
            [(0, 0), (0, 1), (0, 2), (0, 3)]
        );
        let mut unanswered = unmeasured();
        let mut peer = unmeasured();
        unanswered.poll(0, &[]);
        unanswered
            .receive(&peer.poll(950, &[])[0], 950)
            .expect("peer is sending");
        assert!(unanswered.unanswered_ms(1_000) >= 1_000);
        assert_eq!(
            input_bundle_ranges(unanswered, 1_000),
            [(0, 0), (0, 1), (1, 2), (1, 3)]
        );
    }

    #[test]
    fn a_first_ack_behind_a_return_burst_does_not_prove_uplink_starvation() {
        let (conn, _) = first_round_trip(560);
        assert_eq!(conn.out_queue_ms(), 0.0);
        assert_eq!(conn.path_capacity_bytes_per_second(560), None);
        assert_eq!(input_bundle_ranges(conn, 560), [(0, 0), (0, 1), (0, 2), (0, 3)]);
    }

    #[test]
    fn a_queued_startup_needs_a_clean_measurement_before_it_reopens() {
        let mut startup = InputStartup::Waiting;
        let (mut conn, mut peer) = first_round_trip(1_450);
        let bound = Some(2.0 * 30.0 + 1_000.0 / 30.0);
        assert!(startup.limits_copies(&conn, 1_450, bound, 1_000.0 / 30.0, None));
        for (sent, rtt, limited) in [(2_000, 200, true), (3_000, 60, false), (15_000, 1_450, false)] {
            conn.send(Channel::Unreliable, vec![1; 20], 0).expect("queued");
            peer.receive(&conn.poll(sent, &[])[0], sent + 30).expect("packet");
            conn.receive(&peer.poll(sent + 30, &[])[0], sent + rtt)
                .expect("ack");
            assert_eq!(conn.minimum_round_trip_ms(), Some(rtt as f64));
            let now = sent + rtt;
            let capacity = conn.path_capacity_bytes_per_second(now);
            assert_eq!(capacity, None);
            assert_eq!(
                startup.limits_copies(&conn, now, bound, 1_000.0 / 30.0, capacity),
                limited
            );
        }
    }

    #[test]
    fn a_delayed_return_ack_after_a_short_round_trip_keeps_input_redundancy() {
        let (mut conn, mut remote) = first_round_trip(60);
        // The second delayed return confirms the new RTT to the smoothed estimator.
        for sent in [1_000, 3_000] {
            conn.send(Channel::Unreliable, vec![1; 20], 0).expect("queued");
            remote
                .receive(&conn.poll(sent, &[])[0], sent + 30)
                .expect("packet");
            conn.receive(&remote.poll(sent + 30, &[])[0], sent + 1_450)
                .expect("late ack");
        }
        assert!(conn.stats().rtt_ms > 150.0);
        assert!(conn.stats().min_rtt_ms <= 60.0);
        assert_eq!(conn.out_queue_ms(), 0.0);
        assert_eq!(conn.path_capacity_bytes_per_second(4_450), None);
        assert_eq!(input_bundle_ranges(conn, 4_450), [(0, 0), (0, 1), (0, 2), (0, 3)]);
    }

    #[test]
    fn an_outbound_queue_after_a_short_first_round_trip_uses_normal_input_redundancy() {
        let (mut conn, mut remote) = first_round_trip(60);
        conn.send(Channel::Unreliable, vec![1; 20], 0).expect("queued");
        remote.receive(&conn.poll(1_000, &[])[0], 1_930).expect("packet");
        conn.receive(&remote.poll(1_930, &[])[0], 1_960).expect("ack");
        assert!(conn.out_queue_ms() > 850.0);
        assert_eq!(conn.path_capacity_bytes_per_second(1_960), None);
        assert_eq!(input_bundle_ranges(conn, 1_960), [(0, 0), (0, 1), (0, 2), (0, 3)]);
    }

    #[test]
    fn the_rtt_lead_leaves_room_for_two_input_ticks() {
        for rate in [60, 240] {
            let mut conn = Connection::new(LinkConfig::default());
            let mut remote = Connection::new(LinkConfig::default());
            remote.receive(&conn.poll(0, &[])[0], 0).expect("packet");
            conn.receive(&remote.poll(1900, &[])[0], 1900).expect("ack");
            let client = clock_client(conn, rate);
            let input_tick = client.estimated_server_tick(20_000) + 2;
            let mut driver = crate::tick::TickDriver::<u8>::new(64);
            for _ in 0..100 {
                driver.advance(|_, _| {});
            }
            driver.add_peer(PeerId(1));
            assert!(
                driver.push_input(PeerId(1), input_tick, 7),
                "estimated input {input_tick} at rate {rate} must fit the server horizon"
            );
        }
    }

    #[test]
    fn a_late_ack_keeps_60hz_estimated_inputs_storable() {
        let mut conn = Connection::new(LinkConfig::default());
        let mut remote = Connection::new(LinkConfig::default());
        remote.receive(&conn.poll(0, &[])[0], 0).expect("packet");
        conn.receive(&remote.poll(40, &[])[0], 40).expect("ack");
        conn.send(Channel::GAME_RPC, vec![1], 0).expect("queued");
        remote.receive(&conn.poll(50, &[])[0], 50).expect("packet");
        let late = remote.poll(60, &[]);
        conn.poll(2051, &[]);
        conn.receive(&late[0], 20_000).expect("late ack");
        let client = clock_client(conn, 60);
        let input_tick = client.estimated_server_tick(20_000) + 2;
        let mut driver = crate::tick::TickDriver::<u8>::new(64);
        for _ in 0..100 {
            driver.advance(|_, _| {});
        }
        driver.add_peer(PeerId(1));
        assert!(
            driver.push_input(PeerId(1), input_tick, 7),
            "post-stall estimated input {input_tick} must fit"
        );
        assert_eq!(client.conn.as_ref().expect("connection").stats().rtt_ms, 40.0);
    }

    #[test]
    fn a_tick_sync_cannot_jump_past_the_clock() {
        assert!(sync_too_far(u64::MAX, 100, 60));
        assert!(sync_too_far(100 + 601, 100, 60));
        assert!(!sync_too_far(100 + 600, 100, 60));
        // A server behind the estimate is the anchor's rule, not this one's.
        assert!(!sync_too_far(5, 100, 60));
        // Before the accept the rate is 0; the guard still divides nothing.
        assert!(!sync_too_far(10, 5, 0));
    }

    /// A refused newest bundle does not spend an older input's second copy.
    #[test]
    fn refused_inputs_do_not_spend_the_older_inputs_copies() {
        struct LargeGame;
        impl NetGame for LargeGame {
            type Message = u8;
            type Input = Vec<u8>;
            type JoinData = ();
            const GAME_ID: &'static str = "regia.refused_copy_test";
            const PROTOCOL_VERSION: u32 = 1;
        }
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client = NetClient::<LargeGame, _>::connect(
            net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
            addr,
            ClientConfig::default(),
            &(),
        )
        .expect("client");
        client.conn = Some(Connection::new(LinkConfig::default()));
        client
            .send_input(0, vec![0; 700])
            .expect("first input queued once");
        let header = client.header_bytes();
        let conn = client.conn.as_mut().expect("connection");
        // Fill the bounded essential queue; the one-byte tail leaves no room for a bundle.
        for bytes in [1_000, 1] {
            while conn.queue_unreliable(vec![0; bytes], header, true).is_ok() {}
        }
        assert!(matches!(
            client.send_input(1, vec![1; 700]),
            Err(SendError::Backpressure(_))
        ));
        assert_eq!(
            client.inputs.newest_tick(),
            Some(0),
            "the refused sample was rolled back"
        );
        client.inputs.push(2, vec![2; 700]);
        let ticks: Vec<_> = client
            .inputs
            .bundles_for_send(1_100, 4, 2)
            .into_iter()
            .map(|bundle| bundle.first_tick)
            .collect();
        assert_eq!(
            ticks,
            vec![2, 0],
            "tick 0 still needs its second queued copy after recovery"
        );
    }

    /// A refused redundancy bundle spends no copies after the newest input was accepted.
    #[test]
    fn refused_redundancy_preserves_copies_after_accepting_the_newest_input() {
        struct LargeGame;
        impl NetGame for LargeGame {
            type Message = u8;
            type Input = Vec<u8>;
            type JoinData = ();
            const GAME_ID: &'static str = "regia.refused_redundancy_test";
            const PROTOCOL_VERSION: u32 = 1;
        }
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client = NetClient::<LargeGame, _>::connect(
            net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
            addr,
            ClientConfig::default(),
            &(),
        )
        .expect("client");
        client.conn = Some(Connection::new(LinkConfig::default()));
        client.send_input(0, vec![0; 700]).expect("first copy");
        // A fresh queue represents the first bundle having left. The history still
        // needs its second copy; no acknowledgment has arrived.
        client.conn = Some(Connection::new(LinkConfig::default()));
        let header = client.header_bytes();
        let conn = client.conn.as_mut().expect("connection");
        // 64 records leave 1344 bytes: enough for one 700-byte input, but not two.
        for _ in 0..64 {
            conn.queue_unreliable(vec![0; 1_000], header, true)
                .expect("filler fits");
        }
        client.send_input(2, vec![2; 700]).expect("newest accepted");
        assert_eq!(client.inputs.newest_tick(), Some(2));
        let ticks: Vec<_> = client
            .inputs
            .bundles_for_send(1_100, 4, 2)
            .into_iter()
            .map(|bundle| bundle.first_tick)
            .collect();
        assert_eq!(
            ticks,
            vec![2, 0],
            "the refused older bundle still needs its second queued copy"
        );
    }

    /// The real packet/ACK path supplies the capacity used by cadence selection.
    #[test]
    fn a_measured_packet_pair_selects_the_thin_input_cadence() {
        let mut conn = Connection::new(LinkConfig::default());
        for _ in 0..2 {
            conn.send(Channel::Unreliable, vec![0; 1_000], 0).expect("queued");
        }
        let packets = conn.poll(0, &[]);
        assert_eq!(packets.len(), 2, "one packet pair from the same poll");
        let mut remote = Connection::new(LinkConfig::default());
        for (packet, arrival) in packets.iter().zip([100, 250]) {
            remote.receive(packet, arrival).expect("packet");
            for ack in remote.poll(arrival + 10, &[]) {
                conn.receive(&ack, arrival + 35).expect("ack");
            }
        }
        let capacity = conn.path_capacity_bytes_per_second(285).expect("measured pair");
        assert!(capacity > 6_000.0 && capacity < 8_000.0, "{capacity}");
        let mut client = clock_client(conn, 30);
        client.now_ms = 285;
        assert_eq!(client.input_cadence.interval, 0, "no forced cadence");
        assert_eq!(client.update_input_cadence(0), 2);
        assert_eq!(client.conn.as_ref().expect("connection").ack_ride_ms(), 67);
    }

    #[test]
    fn a_missing_packet_does_not_inflate_the_packet_pair_capacity() {
        let mut conn = Connection::new(LinkConfig::default());
        for _ in 0..3 {
            conn.send(Channel::Unreliable, vec![0; 1_000], 0).expect("queued");
        }
        let packets = conn.poll(0, &[]);
        assert_eq!(packets.len(), 3);
        let mut remote = Connection::new(LinkConfig::default());
        // Packet 1 is lost before the bottleneck. Only packets 0 and 2 are
        // serialized; counting packet 1 would double the capacity estimate.
        for (index, arrival) in [(0, 100), (2, 250)] {
            remote.receive(&packets[index], arrival).expect("packet");
            for ack in remote.poll(arrival + 10, &[]) {
                conn.receive(&ack, arrival + 35).expect("ack");
            }
        }
        let capacity = conn.path_capacity_bytes_per_second(285).expect("received pair");
        assert!(capacity > 6_000.0 && capacity < 8_000.0, "{capacity}");
        let mut client = clock_client(conn, 30);
        client.now_ms = 285;
        assert_eq!(
            client.update_input_cadence(0),
            2,
            "the dropped packet did not widen the link"
        );
    }

    struct HeldGame;
    impl NetGame for HeldGame {
        type Message = u8;
        type Input = Vec<u8>;
        type JoinData = ();
        const GAME_ID: &'static str = "regia.held_first_copy_test";
        const PROTOCOL_VERSION: u32 = 1;
    }

    fn input_client(config: LinkConfig) -> NetClient<HeldGame, crate::socket::LoopbackSocket> {
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client = NetClient::<HeldGame, _>::connect(
            net.bind(addr).expect("bind"),
            addr,
            ClientConfig::default(),
            &(),
        )
        .expect("client");
        client.conn = Some(Connection::new(config));
        client.tick_rate_hz = 30;
        client
    }

    fn held_client() -> NetClient<HeldGame, crate::socket::LoopbackSocket> {
        let mut config = LinkConfig::default();
        // Preserve an already measured cadence while the controller has no new round.
        config.rate.first_flight = true;
        let mut client = input_client(config);
        client.input_cadence.interval = 2;
        client.input_cadence.last_sent_tick = Some(0);
        client.uplink_trim = crate::tick::UplinkTrim {
            carried_bytes_per_second: 8_000.0,
            until_ms: 10_000,
            fits_since_ms: None,
        };
        client
    }

    fn receive_held_inputs(
        client: &mut NetClient<HeldGame, crate::socket::LoopbackSocket>,
    ) -> std::collections::BTreeMap<u64, Vec<u8>> {
        let mut remote = Connection::new(LinkConfig::default());
        let mut received = std::collections::BTreeMap::new();
        for now in (client.now_ms..client.now_ms + 1_000).step_by(10) {
            client.now_ms = now;
            client.release_held_input(now);
            for packet in client.conn.as_mut().expect("connection").poll(now, &[]) {
                remote.receive(&packet, now).expect("packet");
            }
            while let Some((_, message)) = remote.next_message() {
                let mut reader = WireReader::new(&message);
                match reader.u8().expect("lane") {
                    LANE_INPUT => {
                        let bundle = InputBundle::<Vec<u8>>::decode(&mut reader).expect("bundle");
                        received.extend(bundle.iter().map(|(tick, input)| (tick, input.clone())));
                    }
                    LANE_INPUT_RELIABLE => {
                        let tick = reader.u64().expect("reliable tick");
                        received.insert(tick, Vec::<u8>::decode(&mut reader).expect("reliable input"));
                    }
                    lane => panic!("unexpected lane {lane}"),
                }
            }
            for packet in remote.poll(now, &[]) {
                client
                    .conn
                    .as_mut()
                    .expect("connection")
                    .receive(&packet, now)
                    .expect("ack");
            }
        }
        received
    }

    fn held_first_copy(held_bytes: usize, newest_bytes: usize) {
        let mut client = held_client();
        client.send_input(1, vec![1; held_bytes]).expect("held input");
        client.send_input(2, vec![2; newest_bytes]).expect("next input");
        assert_eq!(
            receive_held_inputs(&mut client),
            [(1, vec![1; held_bytes]), (2, vec![2; newest_bytes])]
                .into_iter()
                .collect(),
        );
    }

    #[test]
    fn a_held_large_input_gets_its_first_copy_under_the_uplink_trim() {
        held_first_copy(700, 8);
    }

    #[test]
    fn held_inputs_that_need_two_datagrams_both_get_a_first_copy() {
        held_first_copy(700, 700);
    }

    #[test]
    fn an_oversized_input_is_not_held_for_a_datagram_it_cannot_fit() {
        held_first_copy(2_000, 8);
    }

    fn fill_held_input_queue(client: &mut NetClient<HeldGame, crate::socket::LoopbackSocket>) {
        let header = client.header_bytes();
        let conn = client.conn.as_mut().expect("connection");
        for bytes in [1_000, 1] {
            while conn.queue_unreliable(vec![0; bytes], header, true).is_ok() {}
        }
    }

    #[test]
    fn a_held_input_keeps_its_sampling_offset_for_feedback() {
        let mut client = held_client();
        client.input_cadence.last_sent_tick = Some(10);
        // Catch-up ticks can be sampled in the same frame at distinct offsets.
        client.lead.note_stamp(10, 10.0);
        client.send_input(11, vec![1; 8]).expect("held sample accepted");
        assert_eq!(client.held_input, Some((11, 0)));
        let feedback = LinkFeedback {
            server_tick: 12,
            newest_contiguous_tick: Some(11),
            margin_p50: -1,
            margin_p5: -1,
            margin_p5_tick: Some(11),
            margin_samples: 1,
            inputs_late: 1,
            inputs_missing: 1,
            input_buffer_ticks: 64,
            ..LinkFeedback::default()
        };
        assert_eq!(
            client
                .lead
                .on_feedback(&feedback, 1, 2, |lead| 10.0 + f64::from(lead), 60, 62),
            Some(-1),
        );
        assert_eq!(
            client.lead.lead(),
            Some(3),
            "the held tick's exact offset leaves a one-tick deficit; another tick's offset hides it"
        );
    }

    #[test]
    fn a_refused_next_input_preserves_the_held_sample() {
        let mut client = held_client();
        client.send_input(1, vec![1; 700]).expect("held input");
        fill_held_input_queue(&mut client);
        assert!(matches!(
            client.send_input(2, vec![2; 8]),
            Err(SendError::Backpressure(_))
        ));
        assert_eq!(client.held_input, Some((1, 0)));
        assert_eq!(client.inputs.newest_tick(), Some(1));
    }

    #[test]
    fn a_refused_input_gap_does_not_hide_the_held_first_copy() {
        let mut client = held_client();
        client.send_input(1, vec![1; 700]).expect("held input");
        fill_held_input_queue(&mut client);
        assert!(matches!(
            client.send_input(2, vec![2; 8]),
            Err(SendError::Backpressure(_))
        ));
        let refused_last_sent = client.input_cadence.last_sent_tick;
        // The filler queue drains without an acknowledgment of the held input.
        let mut config = LinkConfig::default();
        config.rate.first_flight = true;
        client.conn = Some(Connection::new(config));
        client.send_input(3, vec![3; 8]).expect("next accepted input");
        assert_eq!(
            receive_held_inputs(&mut client),
            [(1, vec![1; 700]), (3, vec![3; 8])].into_iter().collect(),
            "the refused tick cannot hide an accepted first copy"
        );
        assert_eq!(refused_last_sent, Some(0), "refusal cannot advance the cadence");
    }

    #[test]
    fn refusing_a_separate_held_copy_does_not_accept_the_next_sample() {
        let mut client = held_client();
        client.send_input(1, vec![1; 700]).expect("held input");
        fill_held_input_queue(&mut client);
        assert!(matches!(
            client.send_input(2, vec![2; 700]),
            Err(SendError::Backpressure(_))
        ));
        assert_eq!(client.held_input, Some((1, 0)));
        assert_eq!(client.inputs.newest_tick(), Some(1));
    }

    #[test]
    fn a_refused_flush_keeps_its_held_input_for_retry() {
        let mut client = held_client();
        client.send_input(1, vec![1; 700]).expect("held input");
        fill_held_input_queue(&mut client);
        client.now_ms = 100;
        client.release_held_input(100);
        assert_eq!(client.held_input, Some((1, 0)), "refusal retains the held sample");
        let mut config = LinkConfig::default();
        config.rate.first_flight = true;
        // The queue has drained without an acknowledgment of the held input.
        client.conn = Some(Connection::new(config));
        assert_eq!(
            receive_held_inputs(&mut client),
            [(1, vec![1; 700])].into_iter().collect()
        );
        assert_eq!(client.held_input, None);
    }

    /// A tick restart (`PushUndo::Restarted`, more than `MAX_UNACKED_INPUTS` back) clears the
    /// history's delivered set, but `sent_bundles` keeps the old numbering's bundles. An ack
    /// for one that arrives after the restart marks the old tick delivered in the new
    /// numbering, and the window stays anchored there: when the game reaches that tick again,
    /// `push_undoable` returns `Nothing` and the input is never remembered or sent.
    #[test]
    fn review_b_a_stale_delivery_after_a_tick_restart_does_not_block_the_new_numbering() {
        let net = crate::socket::LoopbackNet::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 7000));
        let mut client = NetClient::<HeldGame, _>::connect(
            net.bind(addr).expect("bind"),
            addr,
            ClientConfig::default(),
            &(),
        )
        .expect("client");
        client.conn = Some(Connection::new(LinkConfig::default()));
        client.tick_rate_hz = 30;
        let mut remote = Connection::new(LinkConfig::default());
        client.send_input(1_000, vec![1]).expect("sent");
        for packet in client.conn.as_mut().expect("connection").poll(0, &[]) {
            remote.receive(&packet, 5).expect("packet");
        }
        // More than 64 ticks back: the game restarted its numbering.
        client.send_input(0, vec![2]).expect("restart");
        for packet in remote.poll(20, &[]) {
            client
                .conn
                .as_mut()
                .expect("connection")
                .receive(&packet, 25)
                .expect("ack");
        }
        // This send takes the old bundle's ack.
        client.send_input(1, vec![3]).expect("sent");
        client.send_input(1_000, vec![4]).expect("sent");
        assert_eq!(
            client.inputs.get(1_000),
            Some(&vec![4]),
            "the new numbering's tick 1000 was dropped as already delivered"
        );
    }

    #[test]
    fn catchup_input_coalescing_triggers_only_after_frame_stall() {
        let mut client = input_client(LinkConfig::default());
        // A lead increase can hand out two ticks at the same time on a healthy link.
        client.now_ms = 16;
        client.send_input(1, vec![1]).expect("t1");
        client.now_ms = 32;
        client.send_input(2, vec![2]).expect("t2");
        client.send_input(3, vec![3]).expect("t3");
        assert_eq!(
            client.catchup_inputs_coalesced(),
            0,
            "healthy 16 ms frame must not coalesce lead-step bundles"
        );
        assert_eq!(client.sent_bundles.len(), 3);
        let _ = client.conn.as_mut().expect("conn").poll(32, &[]);

        // After a stall, the last bundle covers all four catch-up ticks.
        client.now_ms = 282;
        for t in 4..=7u64 {
            client.send_input(t, vec![t as u8]).expect("catchup");
        }
        assert_eq!(
            client.catchup_inputs_coalesced(),
            3,
            "stalled 250 ms frame must coalesce overlapping catch-up bundles"
        );
        // If the next datagram holds just one sample, tick 6 still needs its second copy.
        // Its cancelled bundle and its surviving copy must count as one transmission.
        let one = crate::tick::BUNDLE_HEADER_BYTES + client.inputs.newest_bytes(1);
        let plan = client.inputs.plan_bundles(one, 2, 2);
        assert_eq!(plan.len(), 2);
        assert_eq!((plan[0].first_tick, plan[1].first_tick), (7, 6));
    }
}
