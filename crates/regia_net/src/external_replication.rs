// SPDX-License-Identifier: MPL-2.0
//! Replication for a simulation that lives outside the ECS (spec 120 § 8.6, ADR-8186).
//!
//! A game whose authoritative state is its own data (a lockstep-capable sim, a server written
//! against plain structs) still wants what the ECS replication path gives an ECS world: per-client
//! relevance with hysteresis, priority accumulators, distance rate tiers, a byte budget per client
//! and acknowledged-baseline deltas. [`ExternalReplication`] provides those over the standalone
//! [`SnapshotEncoder`]; [`ExternalInterpolator`] is the client side (decode, acknowledge,
//! interpolate between received states).
//!
//! The game supplies:
//!
//! - **entity keys** ([`ExternalKey`]: its own ids, mapped one to one onto [`NetId`]s on the wire),
//! - **positions** for relevance and a **class** per entity ([`ExternalClass`]: relevance shape,
//!   priority, rate tiers, refresh interval),
//! - a **priority function** and the **record codec** ([`ExternalSource`]: one value per field of
//!   the game's [`SnapshotSchema`]),
//! - per client: viewpoints, acknowledgements and (optionally) the rate it declared and the
//!   congestion controller's allowance.
//!
//! The engine provides the rest, with the same code the ECS path runs below its adapters: the
//! banded interest grid, the hysteresis rule and the rate tiers of [`crate::interest`], the
//! priority gain and the carry-over budget of [`crate::send`], and one [`SnapshotEncoder`] stream
//! (acknowledged baselines, budgeted packing by priority) per client. Nothing here needs the `ecs`
//! feature.
//!
//! One send tick, per client: grid candidates around each viewpoint plus the entities it already
//! holds plus world-relevant entities; the hysteresis test decides what it holds; each held entity's
//! accumulator grows by `class priority × game priority × distance factor`. Each held entity is
//! then either *offered* (it changed since the record the client last got and its tier interval
//! has passed, or that record was lost, or its refresh is due) or *deferred* (the client already
//! applied its current state, the record carrying it is still in flight, or its tier interval has
//! not passed). Offered entities are packed by accumulator into one packet of at most
//! `min(per-send budget, max_packet_bytes)` bytes ([`SnapshotEncoder::encode_selecting`]). Included
//! records reset their accumulator; budget-omitted ones keep growing, so nothing starves.
//!
//! A send runs in four phases (ADR-16100, ADR-16345): each client's relevance (read-only), then on
//! the calling thread the game's calls (each relevant entity's priority for the client, and its
//! record once per send tick, quantized once into wire keys every client's encode reads), then
//! each client's ranking and encode, then the packets published in client id order.
//! [`ExternalReplication::send_tick`] runs the per-client phases one client after another;
//! [`ExternalReplication::send_tick_parallel`] runs them as jobs on the compute pool. The game is
//! called in the same order either way, and the packets, counters and baselines are identical for
//! any worker count.
//!
//! A client enabled with [`ExternalReplication::set_multi_datagram`] (ADR-16291) gets more packets
//! in the same send while records are left over and budget remains, each of at most
//! `min(remaining budget, max_packet_bytes)` bytes and at most [`MAX_DATAGRAMS_PER_SEND`] per send
//! ([`SnapshotEncoder::encode_sibling`]). Every packet of a send names the same baseline and carries
//! records the earlier ones did not, so a lost packet costs only its own records. The next send
//! deltas against a merged baseline: the acknowledged packet plus the other packets of its send the
//! client applied. A send whose records fit one packet is byte-identical to the one-packet path.
//!
//! Per-entity delivery, not the baseline chain, decides what the client shows: a deferred entity
//! stays at the acknowledged baseline's state in the codec's chain (so the decoder's world may
//! show an older state for it), while [`ExternalInterpolator`] keeps every entity at the newest
//! record it applied. The client's [`ExternalAck`] therefore names both its newest baseline (the
//! delta base) and the packets whose records it applied (a 64-packet bitfield, the same idea as
//! the transport's ack ranges); a record whose packet the client reports missing is sent again.
//!
//! The ranking and encode phase is one job per client ([`crate::encode_jobs`]).
//! [`ExternalReplication::encode_jobs`] reports each job's work and its wait from the start of
//! that phase. [`ExternalReplication::set_encode_budget_ns`] sets a wait budget; `0` is unlimited,
//! and a positive budget never skips a client (ADR-16441).
//!
//! # Visibility
//!
//! Relevance decides what a client *needs*; visibility decides what it *may know* (spec 72 § 5.1,
//! the `NetVisibility` rule of the ECS path). Three filters, each of which can only hide, are checked
//! for every relevant entity before its priority, its record or any byte of the packet:
//!
//! - an entity mask against the client's mask ([`ExternalReplication::set_entity_mask`],
//!   [`ExternalReplication::set_client_mask`]): visible when the two share a bit, so a team or
//!   fog-of-war bitset is one AND per entity per client;
//! - per-entity allow and deny lists ([`ExternalVisibility`], the `NetVisibility` lists);
//! - the game's predicate [`ExternalSource::visible`] (line of sight, stealth, a per-tick visible set).
//!
//! A hidden entity is not in the client's world for that send: the client's per-entity state for it
//! (accumulator, tier, last record) is dropped at once, no record source call is made for it on its
//! behalf, and the codec sends a remove against any baseline that still holds it, repeated until the
//! client acknowledges a baseline without it. When it becomes visible again it starts as a new entity
//! for that client: an add, or a delta against a baseline the client provably holds. Nothing about a
//! hidden entity reaches the client: not its id, not its state, not its share of the byte budget. The
//! filter never shows an entity to its controlling client by default, because the external path
//! does not track which client controls an entity (the ECS path does): a game that wants a client
//! to always see the entities it controls includes them in its masks, lists or predicate. [`ExternalReplication::is_visible`] gives the same answer for the game's own
//! channels (events, chat, sounds), so they can apply the rule the snapshot stream applies.
//!
//! The stored records are a [`FieldValue`] list per entity and the engine does not read them, so a
//! hidden entity's id that a game writes into another entity's field reaches a client of that other
//! entity: the filter hides only the entity's own records, not cross-entity references. A
//! game must not embed a hidden entity's [`NetId`] in another entity's fields (keep a separate,
//! right-sized id channel for such links, or gate the field on [`ExternalReplication::is_visible`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Debug;
use std::hash::Hash;
use std::marker::PhantomData;

use glam::Vec3;
// The `Resource` derive emits `bevy_ecs::` paths: the prelude re-exports the crate under that name.
#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::fast_map::FastMap;
use crate::interest::{GridAt, InterestGrid, RateTier, RateTiers, RelevanceShape, spatial_limit};
use crate::model::{NetId, NetTick, PeerId};
use crate::send::{MIN_CLIENT_RATE, priority_gain, tick_budget};
use crate::session::JoinWaveStats;
use crate::snapshot_delta::{
    DEFAULT_BASELINE_CAPACITY, EncodeBitSink, EncodeTarget, FieldKind, FieldValue, KeyedEntity, KeyedInput,
    MAX_DEFLATE_LEVEL, MAX_MERGED_BASELINES, RecordSelection, Seq, SharedKeys, SiblingPlan, SnapshotDecoder,
    SnapshotEncoder, SnapshotError, SnapshotSchema, WorldSnapshot, check_keyed_rows, deflate_packet,
};

mod byte_profile;
pub use byte_profile::{
    DEFAULT_BYTE_PROFILE_WINDOW, ExternalByteBy, ExternalByteRow, ExternalByteView, ExternalPacketAccount,
    ExternalProfileError, MAX_BYTE_PROFILE_WINDOW,
};

/// The most budget a client may owe after [`ExternalReplication::charge_bytes`], in sends of its
/// own per-send budget. While a client owes budget it gets no state packet, so the clamp bounds
/// that stretch to this many sends (200 ms, 12 ticks of a 60 Hz simulation sent at 20 Hz). The
/// default [`InterpolatorConfig`] plays 6 ticks behind and runs 2 ahead before it holds, so the
/// client's playback holds for a few ticks and catches up, far below its 30-tick `snap_ticks`
/// jump; bytes past the clamp are counted in
/// [`ExternalClientCounters::charge_clamped_bytes`] instead of deferring entities longer.
pub const MAX_CHARGE_DEBT_SENDS: u32 = 4;

pub(crate) mod contact_lead;
pub use contact_lead::{
    ContactLeadConfig, ContactLeadEntityReport, ContactLeadSnapshot, ContactLeadStats, ContactLeadStatsEntry,
    DEFAULT_CONTACT_BLEND_OUT_HALF_LIFE_MS, DEFAULT_CONTACT_LEAD_TICK_HZ,
    DEFAULT_CONTACT_MAX_CORRECTION_SPEED_MPS, NetContactLeadStats, bounded_view_time_with_lead,
    contact_approach_weight,
};
mod deferral;
mod join_batch;
use deferral::{DeferTier, drift_score, tier_of, tier_priority};
pub use deferral::{
    DeferralOrder, DownstreamCap, ExternalBudgetOrder, PaceSample, StatePace, StatePaceConfig,
};

/// A game's entity key. Keys map one to one onto the wire's [`NetId`]s, so the client can name the
/// game entity a record belongs to.
pub trait ExternalKey: Copy + Eq + Ord + Hash + Debug {
    /// The key's wire id.
    fn net_id(self) -> NetId;
    /// The key of a wire id, or `None` if no key maps to it.
    fn from_net_id(id: NetId) -> Option<Self>;
}

impl ExternalKey for u32 {
    fn net_id(self) -> NetId {
        NetId(self)
    }
    fn from_net_id(id: NetId) -> Option<Self> {
        Some(id.0)
    }
}

impl ExternalKey for u16 {
    fn net_id(self) -> NetId {
        NetId(u32::from(self))
    }
    fn from_net_id(id: NetId) -> Option<Self> {
        u16::try_from(id.0).ok()
    }
}

impl ExternalKey for NetId {
    fn net_id(self) -> NetId {
        self
    }
    fn from_net_id(id: NetId) -> Option<Self> {
        Some(id)
    }
}

/// What the game tells the engine about its entities on a send tick.
pub trait ExternalSource<K: ExternalKey> {
    /// The game's priority multiplier for `key` as seen by `client` (>= 0; a partner game's combat-heat term
    /// is one such input). `distance` is the metres to the client's nearest viewpoint (`None`
    /// without a viewpoint or for a world-relevant entity without one). Default 1.
    fn priority(&self, key: K, client: PeerId, distance: Option<f32>) -> f32 {
        let _ = (key, client, distance);
        1.0
    }

    /// The record codec: writes the entity's state, one value per field of the schema, into `out`
    /// (cleared by the caller). Called at most once per entity per send tick.
    fn record(&self, key: K, out: &mut Vec<FieldValue>);

    /// The entity's speed in metres per second, for [`ExternalBudgetOrder::Deferral`]'s drift
    /// ranking. `None` (the default): the speed between the positions of the last two send ticks.
    fn speed(&self, key: K) -> Option<f32> {
        let _ = key;
        None
    }

    /// Whether `client` may see `key` this send (see the module docs, "Visibility"). `false` hides
    /// the entity from that client: no record, no id, no budget, and a remove if the client holds
    /// it. Called for each entity relevant to the client that the masks and lists did not already
    /// hide, before [`ExternalSource::priority`]. Default `true`.
    fn visible(&self, key: K, client: PeerId) -> bool {
        let _ = (key, client);
        true
    }
}

/// Per-entity allow and deny lists, the `NetVisibility` rule of spec 72 § 5.1 without the ECS:
/// a client in `deny` never sees the entity; with a non-empty `allow`, only the clients in it do.
/// Deny wins over allow. Both lists empty hide nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalVisibility {
    /// When non-empty, the only clients that may see the entity.
    pub allow: Vec<PeerId>,
    /// Clients that never see the entity.
    pub deny: Vec<PeerId>,
}

impl ExternalVisibility {
    /// Whether the lists let `peer` see the entity.
    pub fn allows(&self, peer: PeerId) -> bool {
        !self.deny.contains(&peer) && (self.allow.is_empty() || self.allow.contains(&peer))
    }
}

/// The stored part of the visibility rule: the entity's mask against the client's, then the
/// entity's lists.
fn stored_visible(
    entity_mask: u64,
    lists: Option<&ExternalVisibility>,
    client_mask: u64,
    peer: PeerId,
) -> bool {
    entity_mask & client_mask != 0 && lists.is_none_or(|l| l.allows(peer))
}

/// A relevance and rate class of entities (the external path's `NetProfile`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalClass {
    /// Where the entity is relevant: within a radius of a viewpoint (with hysteresis), or everywhere.
    pub relevance: RelevanceShape,
    /// Base priority (> 0): accumulator gain per send tick before the game's and the distance factor.
    pub priority: f32,
    /// Distance send-rate tiers (spec 120 § 8.3); `None`: every send.
    pub rate_tiers: Option<RateTiers>,
    /// Longest gap, in ticks, between two records of a held entity; at the limit the record is
    /// forced (ranked first, never deferred). `None`: no forced refresh.
    pub max_interval_ticks: Option<u32>,
}

impl Default for ExternalClass {
    fn default() -> Self {
        Self {
            relevance: RelevanceShape::Spatial {
                radius: 300.0,
                hysteresis: 0.1,
            },
            priority: 1.0,
            rate_tiers: None,
            max_interval_ticks: None,
        }
    }
}

/// Settings of an [`ExternalReplication`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalConfig {
    /// The simulation's fixed tick rate in Hz.
    pub tick_hz: f64,
    /// A packet goes to each client every this many ticks (`tick % send_every_ticks == 0`).
    pub send_every_ticks: u32,
    /// The project's per-client rate in bytes per second (the same default as
    /// `NetSettings::client_rate_bytes`).
    pub rate: u32,
    /// Largest packet in bytes (one datagram's payload).
    pub max_packet_bytes: usize,
    /// Interest grid cell size in metres.
    pub cell_m: f32,
    /// Baselines each client's encoder keeps: size it to the worst round trip in sends.
    pub baseline_capacity: usize,
    /// The classes; an entity names one by index. Empty means one default class.
    pub classes: Vec<ExternalClass>,
    /// How a client's offered records are packed when they do not all fit its budget.
    pub budget_order: ExternalBudgetOrder,
}

impl Default for ExternalConfig {
    fn default() -> Self {
        Self {
            tick_hz: 60.0,
            send_every_ticks: 1,
            rate: 49_152,
            max_packet_bytes: 1200,
            cell_m: 64.0,
            baseline_capacity: DEFAULT_BASELINE_CAPACITY,
            classes: Vec::new(),
            budget_order: ExternalBudgetOrder::Priority,
        }
    }
}

impl ExternalConfig {
    /// Checks the settings.
    pub fn validate(&self) -> Result<(), ExternalError> {
        let bad = |field: &'static str, message: String| Err(ExternalError::InvalidConfig { field, message });
        if !(self.tick_hz > 0.0 && self.tick_hz.is_finite()) {
            return bad("tick_hz", format!("must be > 0, is {}", self.tick_hz));
        }
        if self.send_every_ticks == 0 {
            return bad("send_every_ticks", "must be >= 1".into());
        }
        if self.rate < MIN_CLIENT_RATE {
            return bad("rate", format!("must be >= {MIN_CLIENT_RATE}, is {}", self.rate));
        }
        if self.max_packet_bytes < 64 {
            return bad(
                "max_packet_bytes",
                format!("must be >= 64, is {}", self.max_packet_bytes),
            );
        }
        if !(self.cell_m > 0.0 && self.cell_m.is_finite()) {
            return bad("cell_m", format!("must be > 0, is {}", self.cell_m));
        }
        if self.classes.len() > usize::from(u16::MAX) {
            return bad("classes", format!("at most {} classes", u16::MAX));
        }
        if let ExternalBudgetOrder::Deferral(order) = &self.budget_order {
            order
                .check()
                .map_err(|(field, message)| ExternalError::InvalidConfig { field, message })?;
        }
        for class in &self.classes {
            if !(class.priority > 0.0 && class.priority.is_finite()) {
                return bad("classes.priority", format!("must be > 0, is {}", class.priority));
            }
            if let RelevanceShape::Spatial { radius, hysteresis } = class.relevance
                && !(radius > 0.0 && radius.is_finite() && (0.0..=1.0).contains(&hysteresis))
            {
                return bad(
                    "classes.relevance",
                    format!("radius must be > 0 and hysteresis in 0..=1, are {radius} and {hysteresis}"),
                );
            }
            if let Some(t) = &class.rate_tiers {
                t.check()
                    .map_err(|(field, message)| ExternalError::InvalidConfig { field, message })?;
            }
        }
        Ok(())
    }
}

/// [`JoinPacing::cap_bytes_per_s`]'s default: 55 KiB in any one second.
pub const DEFAULT_JOIN_CAP_BYTES_PER_S: u32 = 56_320;

/// How a joining client is sent its first state (ADR-16369). A client is *joining* from
/// [`ExternalReplication::add_client`] until it acknowledges every packet of a send that carried
/// all the records relevant to it (its first full state), or for at most
/// [`JoinPacing::max_window_s`]. Only a
/// joining client's sends change; every other client's packets are byte-identical with any
/// setting.
///
/// While a client joins, its packets are deflated (snapshot packet version 3,
/// [`crate::snapshot_delta::deflate_packet`]) when that makes them smaller, and its wire bytes in
/// any sliding second stay at or below the cap: a send gets `min(rate budget, cap minus the
/// bytes of the client's sends in the second before it)`. The rate budget and its carry count
/// the bytes on the wire, so what deflate saves goes into more records sooner.
///
/// A decoder of snapshot packet version 2 only refuses deflated packets
/// ([`SnapshotError::UnsupportedVersion`]): a host whose clients may run such a build bumps its
/// game protocol version, so the handshake refuses them, or sets `deflate_level` to 0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JoinPacing {
    /// The most bytes a joining client is sent in any sliding second (0: no cap; otherwise at
    /// least [`MIN_CLIENT_RATE`]).
    pub cap_bytes_per_s: u32,
    /// Raw deflate level of a joining client's packets (0: no deflate; 1, the default, is the
    /// fastest; at most [`crate::snapshot_delta::MAX_DEFLATE_LEVEL`]).
    pub deflate_level: u8,
    /// The longest a client stays joining, in seconds (> 0): a client whose relevant state never
    /// fits one send (the cap or the rate below its changes) ends its join window here.
    pub max_window_s: f64,
}

impl JoinPacing {
    /// No cap and no deflate: every send as without join pacing (the window is still measured
    /// for [`ExternalJoinStats`]).
    pub const OFF: Self = Self {
        cap_bytes_per_s: 0,
        deflate_level: 0,
        max_window_s: 10.0,
    };

    /// Checks the settings.
    pub fn validate(&self) -> Result<(), ExternalError> {
        let bad = |field: &'static str, message: String| Err(ExternalError::InvalidConfig { field, message });
        if self.cap_bytes_per_s != 0 && self.cap_bytes_per_s < MIN_CLIENT_RATE {
            return bad(
                "join.cap_bytes_per_s",
                format!("must be 0 or >= {MIN_CLIENT_RATE}, is {}", self.cap_bytes_per_s),
            );
        }
        if self.deflate_level > MAX_DEFLATE_LEVEL {
            return bad(
                "join.deflate_level",
                format!("must be <= {MAX_DEFLATE_LEVEL}, is {}", self.deflate_level),
            );
        }
        if !(self.max_window_s > 0.0 && self.max_window_s.is_finite()) {
            return bad(
                "join.max_window_s",
                format!("must be > 0, is {}", self.max_window_s),
            );
        }
        Ok(())
    }
}

impl Default for JoinPacing {
    fn default() -> Self {
        Self {
            cap_bytes_per_s: DEFAULT_JOIN_CAP_BYTES_PER_S,
            deflate_level: 1,
            max_window_s: 10.0,
        }
    }
}

/// One client's join window (see [`JoinPacing`]).
#[derive(Debug, Clone)]
struct JoinState {
    active: bool,
    /// Shared only after identical encoder transitions from identical initial state.
    history: Option<std::sync::Arc<()>>,
    /// First send skipped for insufficient budget in the current run of skips.
    waiting_since: Option<u32>,
    /// This job encoded a full send, excluding reused packets and additional siblings.
    encoded_full: bool,
    /// The tick of the client's first packet.
    first_send: Option<u32>,
    /// `(send tick, wire bytes)` of the client's sends in the last second, oldest first.
    window: VecDeque<(u32, u32)>,
    busiest_second: u32,
    /// The packets and tick of each complete send while joining, oldest first: sends whose
    /// packets together carried every record the client was offered.
    complete: VecDeque<(Vec<Seq>, u32)>,
    first_state_ticks: Option<u32>,
    packets: u64,
    deflated_packets: u64,
    raw_bytes: u64,
    wire_bytes: u64,
}

impl JoinState {
    fn new() -> Self {
        Self {
            active: true,
            history: None,
            waiting_since: None,
            encoded_full: false,
            first_send: None,
            window: VecDeque::new(),
            busiest_second: 0,
            complete: VecDeque::new(),
            first_state_ticks: None,
            packets: 0,
            deflated_packets: 0,
            raw_bytes: 0,
            wire_bytes: 0,
        }
    }

    /// Bytes of the sends after `tick - window_ticks` and before `tick`.
    fn recent_bytes(&self, tick: u32, window_ticks: u32) -> u64 {
        self.window
            .iter()
            .filter(|(at, _)| {
                let age = tick.wrapping_sub(*at);
                age > 0 && age < window_ticks
            })
            .map(|(_, bytes)| u64::from(*bytes))
            .sum()
    }

    /// Records a send of `bytes` wire bytes at `tick` and the busiest second so far.
    fn record_send(&mut self, tick: u32, bytes: u32, window_ticks: u32) {
        while self
            .window
            .front()
            .is_some_and(|(at, _)| tick.wrapping_sub(*at) >= window_ticks)
        {
            self.window.pop_front();
        }
        let second = self
            .recent_bytes(tick, window_ticks)
            .saturating_add(u64::from(bytes));
        self.busiest_second = self.busiest_second.max(u32::try_from(second).unwrap_or(u32::MAX));
        self.window.push_back((tick, bytes));
        self.first_send.get_or_insert(tick);
    }

    fn end(&mut self) {
        self.active = false;
        self.history = None;
        self.waiting_since = None;
        self.window = VecDeque::new();
        self.complete = VecDeque::new();
    }
}

/// One client's join in [`ExternalClientStats`] (see [`JoinPacing`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct ExternalJoinStats {
    /// The client is still joining.
    pub joining: bool,
    /// The most wire bytes the client was sent in one sliding second while joining.
    pub busiest_second_bytes: u32,
    /// Ticks from the client's first packet to the send that completed its state, once it
    /// acknowledged that send's packets (`None` while joining, or when the window timed out).
    pub first_state_ticks: Option<u32>,
    /// Packets sent while joining.
    pub packets: u64,
    /// Of those, packets sent deflated.
    pub deflated_packets: u64,
    /// Bytes of those packets before deflate.
    pub raw_bytes: u64,
    /// Bytes of those packets on the wire.
    pub wire_bytes: u64,
    /// `raw_bytes / wire_bytes` (1 before any packet, or without deflate).
    pub deflate_ratio: f32,
}

/// Why an external replication call failed. [`ExternalError::code`] is the stable code a host
/// reports to agents.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ExternalError {
    /// A setting is out of range.
    #[error("invalid external replication setting `{field}`: {message}")]
    InvalidConfig {
        /// The setting.
        field: &'static str,
        /// What is wrong.
        message: String,
    },
    /// No client with this id was added.
    #[error("unknown client {0:?}")]
    UnknownClient(PeerId),
    /// A client with this id already exists.
    #[error("client {0:?} already exists")]
    DuplicateClient(PeerId),
    /// An entity names a class the config does not have.
    #[error("unknown class {class} (the config has {count})")]
    UnknownClass {
        /// The class index.
        class: u16,
        /// How many classes the config has.
        count: usize,
    },
    /// An entity's position is not finite.
    #[error("entity position is not finite")]
    BadPosition,
    /// The codec refused a client's packet (usually a record that does not match the schema).
    #[error("encoding for client {peer:?} failed: {error}")]
    Encode {
        /// The client.
        peer: PeerId,
        /// The codec's error.
        error: SnapshotError,
    },
    /// The client could not decode a packet (it is dropped; the stream recovers on the next one).
    #[error("decoding failed: {0}")]
    Decode(SnapshotError),
    /// After [`ExternalInterpolator::reset_stream`], a packet that cannot start a fresh stream (a
    /// delta, or a full packet numbered past the decoder's baseline capacity) was refused: it is
    /// taken to be from the previous server's stream.
    #[error("packet {seq:?} is not the start of a new stream (stale previous-server packet)")]
    StaleStream {
        /// The refused packet's sequence (0 when it did not decode far enough to read one).
        seq: Seq,
    },
}

impl ExternalError {
    /// The stable lowercase code of the error (agent replies, logs).
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig { .. } => "invalid_config",
            Self::UnknownClient(_) => "unknown_client",
            Self::DuplicateClient(_) => "duplicate_client",
            Self::UnknownClass { .. } => "unknown_class",
            Self::BadPosition => "bad_position",
            Self::Encode { .. } => "encode_failed",
            Self::Decode(_) => "decode_failed",
            Self::StaleStream { .. } => "stale_stream",
        }
    }
}

/// A client's acknowledgement (spec 120 § 8.6), sent back on any channel. [`ExternalAck::to_bytes`]
/// is a fixed 16-byte little-endian form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExternalAck {
    /// The newest baseline the client holds: the server deltas against it.
    pub baseline: Seq,
    /// The newest packet whose records the client applied.
    pub applied: Seq,
    /// Bit `i` set: packet `applied - 1 - i` was applied too.
    pub applied_bits: u64,
}

impl ExternalAck {
    /// Bytes of [`ExternalAck::to_bytes`].
    pub const BYTES: usize = 16;

    /// The 16-byte form: `baseline u32le | applied u32le | applied_bits u64le`.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut out = [0u8; Self::BYTES];
        out[..4].copy_from_slice(&self.baseline.0.to_le_bytes());
        out[4..8].copy_from_slice(&self.applied.0.to_le_bytes());
        out[8..].copy_from_slice(&self.applied_bits.to_le_bytes());
        out
    }

    /// Reads [`ExternalAck::to_bytes`]; `None` unless `bytes` is exactly 16 bytes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; Self::BYTES] = bytes.try_into().ok()?;
        let (b, rest) = bytes.split_first_chunk::<4>()?;
        let (a, bits) = rest.split_first_chunk::<4>()?;
        let bits: [u8; 8] = (*bits).try_into().ok()?;
        Some(Self {
            baseline: Seq(u32::from_le_bytes(*b)),
            applied: Seq(u32::from_le_bytes(*a)),
            applied_bits: u64::from_le_bytes(bits),
        })
    }
}

/// Serial order of sequence numbers (RFC 1982): `a` is newer than `b`.
fn seq_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Sequences behind the newest applied one that a lost packet is judged lost after (covers the
/// reorder the client may still see).
const LOST_AFTER: u32 = 3;

/// Most packets one send may carry to one client with [`ExternalReplication::set_multi_datagram`]
/// (ADR-16291). Keeps one send's packets well inside the 64-packet acknowledgement bitfield and the
/// codec's baseline rings.
pub const MAX_DATAGRAMS_PER_SEND: u32 = 8;

/// Smallest remaining budget, in bytes, that starts another packet in the same send: below it the
/// packet and datagram headers would outweigh the records (the budget carries instead).
pub const MIN_EXTRA_DATAGRAM_BYTES: usize = 128;

/// The packets a client applied, over the last 256 sequences.
#[derive(Debug, Clone, Default)]
struct Receipts {
    newest: Option<u32>,
    /// Bit `k` of the 256: sequence `newest - k` was applied.
    bits: [u64; 4],
}

/// What the server knows of one packet's delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Applied,
    InFlight,
    Lost,
}

impl Receipts {
    fn set(&mut self, seq: u32) {
        let Some(newest) = self.newest else {
            self.newest = Some(seq);
            self.bits = [1, 0, 0, 0];
            return;
        };
        if seq_newer(seq, newest) {
            let shift = seq.wrapping_sub(newest);
            self.shift(shift);
            self.newest = Some(seq);
            self.bits[0] |= 1;
        } else {
            let k = newest.wrapping_sub(seq);
            if k < 256 {
                self.bits[(k / 64) as usize] |= 1 << (k % 64);
            }
        }
    }

    /// Moves every bit `by` positions toward older sequences.
    fn shift(&mut self, by: u32) {
        if by >= 256 {
            self.bits = [0; 4];
            return;
        }
        let (words, bits) = ((by / 64) as usize, by % 64);
        let old = self.bits;
        for (i, w) in self.bits.iter_mut().enumerate() {
            let lo = i
                .checked_sub(words)
                .and_then(|j| old.get(j))
                .copied()
                .unwrap_or(0);
            let carry = if bits == 0 {
                0
            } else {
                i.checked_sub(words + 1)
                    .and_then(|j| old.get(j))
                    .map_or(0, |v| v >> (64 - bits))
            };
            *w = (lo << bits) | carry;
        }
    }

    fn take(&mut self, ack: &ExternalAck) {
        self.set(ack.applied.0);
        for i in 0..64u32 {
            if (ack.applied_bits >> i) & 1 == 1 {
                self.set(ack.applied.0.wrapping_sub(1 + i));
            }
        }
    }

    fn delivery(&self, seq: Seq) -> Delivery {
        let Some(newest) = self.newest else {
            return Delivery::InFlight;
        };
        if seq_newer(seq.0, newest) {
            return Delivery::InFlight;
        }
        let k = newest.wrapping_sub(seq.0);
        if k >= 256 {
            return Delivery::Lost;
        }
        if (self.bits[(k / 64) as usize] >> (k % 64)) & 1 == 1 {
            Delivery::Applied
        } else if k >= LOST_AFTER {
            Delivery::Lost
        } else {
            Delivery::InFlight
        }
    }
}

/// A 64-bit fingerprint of a record's quantized wire state (what the client would show).
fn record_hash(schema: &SnapshotSchema, record: &[FieldValue]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h = (h ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        h ^= h >> 29;
    };
    for (at, value) in record.iter().enumerate() {
        let q = schema.quantize_value(at, value).unwrap_or(*value);
        match q {
            FieldValue::Bool(b) => mix(u64::from(b)),
            FieldValue::U8(v) => mix(u64::from(v)),
            FieldValue::U16(v) => mix(u64::from(v)),
            FieldValue::U32(v) | FieldValue::Enum(v) => mix(u64::from(v)),
            FieldValue::I32(v) => mix(u64::from(v as u32)),
            FieldValue::F32(v) => mix(u64::from(v.to_bits())),
            FieldValue::Vec3(v) => {
                for c in v.to_array() {
                    mix(u64::from(c.to_bits()));
                }
            }
            FieldValue::Quat(v) => {
                for c in v.to_array() {
                    mix(u64::from(c.to_bits()));
                }
            }
        }
        mix(at as u64 + 1);
    }
    h
}

/// One encoded packet for one client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalPacket {
    /// The client.
    pub peer: PeerId,
    /// The packet's sequence number (the client acknowledges it).
    pub seq: Seq,
    /// The packet bytes ([`SnapshotEncoder`] format).
    pub bytes: Vec<u8>,
}

/// Counters of one client's stream (cumulative unless named `last_*` or `relevant`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ExternalClientCounters {
    /// Packets encoded.
    pub packets: u64,
    /// Packet bytes encoded.
    pub bytes: u64,
    /// Full packets (no usable acknowledged baseline).
    pub full_packets: u64,
    /// Records packed (adds, updates and removes).
    pub records: u64,
    /// Records the byte budget left out (deferred to a later send, never lost).
    pub omitted: u64,
    /// Updates the distance rate tiers held back.
    pub tier_held: u64,
    /// Records sent by distance tier, `[near, mid, far]` (no tiers counts as near).
    pub tier_sent: [u64; 3],
    /// Records sent by [`ExternalBudgetOrder::Deferral`] tier, `[bypass, overdue, in_flight,
    /// normal, spill]` (all zero under [`ExternalBudgetOrder::Priority`]).
    pub defer_sent: [u64; 5],
    /// Send ticks skipped because the budget could not hold even a packet header.
    pub budget_skips: u64,
    /// Acknowledgements taken.
    pub acks: u64,
    /// Acknowledgements ignored (older than the newest, or of a baseline the encoder no longer has).
    pub stale_acks: u64,
    /// Entities the client holds (relevant) after the last send.
    pub relevant: u32,
    /// Relevant entities the visibility filter hid from the client at the last send (they are
    /// not counted in `relevant`).
    pub hidden: u32,
    /// The last send's byte budget for its first packet.
    pub last_budget: u32,
    /// The last send's bytes (every packet of it).
    pub last_bytes: u32,
    /// Bytes the game charged with [`ExternalReplication::charge_bytes`] (sent outside
    /// `send_tick`, such as spawn events).
    pub charged_bytes: u64,
    /// Charged bytes the budget did not take because the debt reached
    /// [`MAX_CHARGE_DEBT_SENDS`] sends of budget.
    pub charge_clamped_bytes: u64,
    /// Sends that carried more than one packet ([`ExternalReplication::set_multi_datagram`]).
    pub multi_sends: u64,
    /// Packets whose delta baseline merged other packets of the acknowledged send (ADR-16291).
    pub merged_baselines: u64,
}

/// One client in [`ExternalStats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExternalClientStats {
    /// The client.
    pub peer: u32,
    /// The rate the budget uses, bytes per second.
    pub rate: u32,
    /// The newest acknowledged sequence.
    pub ack: Option<u32>,
    /// The counters.
    pub counters: ExternalClientCounters,
    /// The client's join window ([`JoinPacing`]).
    pub join: ExternalJoinStats,
    /// Host-side per-seat health and graceful degradation state (ADR-17190).
    pub seat_health: crate::slow_seat::SeatHealth,
}

/// A snapshot of an [`ExternalReplication`] for hosts and agents: a host returns it from its own
/// agent reply (book page `agents/net-external-replication.md`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExternalStats {
    /// Entities indexed.
    pub entities: usize,
    /// The grid's band radii in metres.
    pub band_radii_m: Vec<f32>,
    /// Each client, by id.
    pub clients: Vec<ExternalClientStats>,
    /// Active join windows, distinct full sends encoded and the longest budget wait this tick.
    pub join_wave: JoinWaveStats,
}

/// One published [`ExternalStats`] snapshot in [`NetExternalStats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExternalStatsEntry {
    /// The game tick the host published at.
    pub tick: u32,
    /// How many times this label was published (1 on the first publish).
    pub publishes: u64,
    /// The snapshot, as [`ExternalReplication::stats`] returned it.
    pub stats: ExternalStats,
}

/// External replication stats a host publishes for agents (`net.external_stats`, KI-NT-012,
/// ADR-8892). The replication lives in the game's process, not in an ECS world, so the engine
/// cannot find it: the host calls [`ExternalReplication::publish_stats`] (or [`Self::publish`])
/// under a label, at whatever rate it likes (once a second is plenty: [`ExternalReplication::stats`]
/// allocates one row per client). An ECS resource with the `ecs` feature; a plain value without.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct NetExternalStats {
    entries: BTreeMap<String, ExternalStatsEntry>,
    /// Per-label byte profile copied by [`ExternalReplication::publish_stats`]. Absent when the
    /// profile is off. Not part of [`ExternalStats`], so `net.external_stats` stays the same.
    byte_profiles: BTreeMap<String, byte_profile::PublishedByteProfile>,
    /// `Some(n)` turns the profile on, `None` turns it off. The game applies it.
    byte_profile_requests: BTreeMap<String, Option<u32>>,
}

impl NetExternalStats {
    /// The most labels kept; a new label past it is refused (an existing one still refreshes).
    pub const MAX_LABELS: usize = 16;

    /// Stores `stats` as the newest snapshot of `label`, taken at `tick`. Returns `false` (and
    /// stores nothing) for a new label when [`Self::MAX_LABELS`] labels are already held.
    pub fn publish(&mut self, label: &str, tick: NetTick, stats: ExternalStats) -> bool {
        if let Some(entry) = self.entries.get_mut(label) {
            entry.tick = tick.0;
            entry.publishes += 1;
            entry.stats = stats;
            return true;
        }
        if self.entries.len() >= Self::MAX_LABELS {
            return false;
        }
        self.entries.insert(
            label.to_owned(),
            ExternalStatsEntry {
                tick: tick.0,
                publishes: 1,
                stats,
            },
        );
        true
    }

    /// The newest snapshot of `label`.
    pub fn get(&self, label: &str) -> Option<&ExternalStatsEntry> {
        self.entries.get(label)
    }

    /// Every published snapshot, by label.
    pub fn entries(&self) -> &BTreeMap<String, ExternalStatsEntry> {
        &self.entries
    }

    /// Forgets `label`, its byte profile and its pending profile request; `false` if it was not
    /// published.
    pub fn remove(&mut self, label: &str) -> bool {
        self.clear_byte_profile(label);
        self.take_byte_profile_request(label);
        self.entries.remove(label).is_some()
    }

    /// The number of published labels.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No label is published.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// One entity row (its key is in `ExternalReplication::row_keys`: a row holds no game type, so the
/// per-client jobs may read the rows from several threads whatever the key type).
#[derive(Debug, Clone)]
struct Row {
    pos: Vec3,
    class: u16,
    /// Where the slot sits in the grid (`None`: world-relevant, or a free slot).
    cell: Option<GridAt>,
    alive: bool,
}

/// One client's view of one entity it holds.
#[derive(Debug, Clone, Copy)]
struct Held {
    acc: f32,
    /// The tick of the last record sent.
    last_sent: Option<u32>,
    /// The packet that carried it, and the fingerprint of the state it carried.
    sent: Option<(Seq, u64)>,
    tier: RateTier,
    /// The tick of the newest record the client is known to have applied.
    applied: Option<u32>,
    /// The tick the client started holding the entity.
    since: u32,
    /// Index of the entity's tier in [`ExternalClientCounters::defer_sent`] this send (past its end:
    /// not ranked by the deferral order).
    defer_tier: u8,
}

/// What a send does with one candidate of one client, in candidate order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    /// The client stops holding it (its row is dead, or it left the widened radius).
    Drop,
    /// The client holds it this send.
    Keep,
    /// Nothing (a slot with no record storage).
    Skip,
}

/// One candidate's step: the relevance job sets the slot, kind, class and distance; the game-call
/// phase sets the game priority and the id.
#[derive(Debug, Clone, Copy)]
struct Step {
    slot: u32,
    kind: StepKind,
    class: u16,
    distance: Option<f32>,
    game: f32,
    id: NetId,
    /// The game's speed for the entity ([`ExternalSource::speed`]), asked in the game-call phase
    /// under [`ExternalBudgetOrder::Deferral`] only.
    speed: Option<f32>,
}

impl Step {
    fn drop(slot: u32) -> Self {
        Self {
            slot,
            kind: StepKind::Drop,
            class: 0,
            distance: None,
            game: 0.0,
            id: NetId(0),
            speed: None,
        }
    }
}

/// One client.
#[derive(Debug)]
struct Client {
    encoder: SnapshotEncoder,
    ack: Option<Seq>,
    viewpoints: Vec<Vec3>,
    declared_rate: Option<u32>,
    allowance: Option<u32>,
    carry: f64,
    /// The client's visibility mask: it sees an entity whose mask shares a bit with it.
    mask: u64,
    // det-scan: allow(hash_iteration): derived Debug of replication-only host state, outside lockstep
    held: FastMap<u32, Held>,
    receipts: Receipts,
    counters: ExternalClientCounters,
    /// Reused per send: the entities this client is sent (rows of the shared key table).
    entities: Vec<KeyedEntity>,
    /// Reused per send: `(id, slot)` of the world's entities, sorted by id.
    ids: Vec<(NetId, u32)>,
    /// Reused per send: deferred ids.
    defer: Vec<NetId>,
    /// Reused per send: offered ids (always get a record).
    force: Vec<NetId>,
    /// This send's byte budget (before the packet cap) and packet budget, set by the ranking.
    budget: f64,
    packet_budget: usize,
    /// This send's rate budget: `budget` before the join cap. The carry is taken from it.
    rate_budget: f64,
    /// The join window ([`JoinPacing`]).
    join: JoinState,
    /// Reused per send: candidate slots, sorted.
    cand: Vec<u32>,
    /// Reused per send: one step per candidate that is kept or dropped, in candidate order.
    steps: Vec<Step>,
    /// Whether this client's send ran and how it ended (its packets are in `packets`).
    result: Option<Result<(), ExternalError>>,
    /// Reused per send: the packets of this client's send, `(seq, bytes)` in send order.
    packets: Vec<(Seq, Vec<u8>)>,
    /// Wall time of this client's jobs in the last send, nanoseconds.
    job_ns: u64,
    /// Whether a send may carry several packets (ADR-16291).
    multi: bool,
    /// `(seq, send tick)` of the packets the encoder may still hold as baselines, oldest first.
    sends: VecDeque<(Seq, u32)>,
    /// Reused per send: the packets merged into the delta baseline.
    merge: Vec<Seq>,
    /// Reused per send: ids earlier packets of the send carry, sorted.
    withhold: Vec<NetId>,
    /// The client's own entities (deferral order: they bypass the budget), sorted.
    owned: Vec<NetId>,
    /// The client's view direction (deferral order: the in-view weight).
    facing: Option<Vec3>,
    /// The client's downstream cap.
    downstream: Option<DownstreamCap>,
    /// Running mean of the bytes one record costs in this client's packets.
    record_cost: f64,
    /// Reused per send: `(priority, world index, slot)` of offered in-flight entities.
    in_flight: Vec<(u32, usize, u32)>,
    /// This send's entities that bypass the budget (deferral order).
    bypass: usize,
    /// True when the last send tick skipped this client for a too-small budget (for byte profiling).
    profile_skipped: bool,
    /// Per-packet bit accounts recorded while byte profiling is on (empty when off).
    profile_packets: Vec<byte_profile::ClientPacketCharge>,
    /// Charges of earlier sends, reused so a profiled packet allocates no charge vectors.
    profile_spare: Vec<byte_profile::ClientPacketCharge>,
    /// Server tick of the newest acknowledged baseline packet (`None` until first ack).
    acked_tick: Option<u32>,
    /// Host-side per-seat slow-client health and graceful degradation state (ADR-17190).
    slow_seat: crate::slow_seat::SlowSeatState,
}

impl Client {
    fn new(encoder: SnapshotEncoder) -> Self {
        let sends_cap = encoder.capacity().saturating_add(1);
        Self {
            encoder,
            ack: None,
            viewpoints: Vec::new(),
            declared_rate: None,
            allowance: None,
            carry: 0.0,
            mask: u64::MAX,
            held: FastMap::default(),
            receipts: Receipts::default(),
            counters: ExternalClientCounters::default(),
            entities: Vec::new(),
            ids: Vec::new(),
            defer: Vec::new(),
            force: Vec::new(),
            budget: 0.0,
            packet_budget: 0,
            rate_budget: 0.0,
            join: JoinState::new(),
            cand: Vec::new(),
            steps: Vec::new(),
            result: None,
            packets: Vec::new(),
            job_ns: 0,
            multi: false,
            sends: VecDeque::with_capacity(sends_cap),
            merge: Vec::new(),
            withhold: Vec::new(),
            owned: Vec::new(),
            facing: None,
            downstream: None,
            record_cost: INITIAL_RECORD_COST,
            in_flight: Vec::new(),
            bypass: 0,
            profile_skipped: false,
            profile_packets: Vec::new(),
            profile_spare: Vec::new(),
            acked_tick: None,
            slow_seat: crate::slow_seat::SlowSeatState::default(),
        }
    }

    fn rate(&self, project: u32) -> u32 {
        let mut rate = project;
        if let Some(d) = self.declared_rate {
            rate = rate.min(d.max(MIN_CLIENT_RATE));
        }
        if let Some(a) = self.allowance {
            rate = rate.min(a.max(MIN_CLIENT_RATE));
        }
        if let Some(cap) = self.downstream {
            rate = rate.min(cap.state_rate().max(MIN_CLIENT_RATE));
        }
        rate
    }
}

/// Server-side replication of a game-owned simulation to many clients (spec 120 § 8.6). See the
/// module docs.
#[derive(Debug)]
pub struct ExternalReplication<K: ExternalKey> {
    config: ExternalConfig,
    classes: Vec<ExternalClass>,
    schema: SnapshotSchema,
    grid: InterestGrid,
    rows: Vec<Row>,
    /// Per slot: the row's key (only the calling thread's game-call phase reads it).
    row_keys: Vec<K>,
    // det-scan: allow(hash_iteration): derived Debug of replication-only host lookup state, outside lockstep
    slot_of: FastMap<K, u32>,
    free: Vec<u32>,
    world_slots: BTreeSet<u32>,
    /// The clients, sorted by id (a slice, so the parallel send can hand each job one client).
    clients: Vec<(PeerId, Client)>,
    /// Per slot: this send tick's record of each entity.
    records: RecordCache,
    /// Per slot: the entity's visibility mask (`u64::MAX`, the default, hides from no one).
    vis_mask: Vec<u64>,
    /// Per slot: the entity's allow and deny lists (`None`, the default, hides from no one).
    vis_lists: Vec<Option<ExternalVisibility>>,
    /// Workers of [`Self::send_tick_parallel`] (0: one per compute-pool thread).
    send_workers: usize,
    /// Phase times of the last [`Self::send_tick_parallel`].
    timings: ExternalSendTimings,
    /// How joining clients are sent their first state.
    join: JoinPacing,
    /// Work done on the last tick, before counting active windows at stats collection.
    join_wave: JoinWaveStats,
    /// Send ticks of the byte profile. `None` is off: the send path does not touch the scratch.
    byte_window: Option<u32>,
    /// One ring per client while the profile is on.
    profiles: BTreeMap<PeerId, byte_profile::ClientByteProfile>,
    /// Reused while profiling: `(class index, far)` parallel to a packet's charged records.
    charge_class: Vec<(usize, bool)>,
    /// Wait budget of the ranking and encode jobs, nanoseconds. `0` is unlimited (ADR-16441).
    encode_budget_ns: u64,
    /// Ranking and encode jobs of the last send tick.
    encode_report: crate::encode_jobs::EncodeJobReport,
    /// Host-side policy for detecting and gracefully degrading slow or thin seats (ADR-17190).
    slow_seat_policy: crate::slow_seat::SlowSeatPolicy,
}

impl<K: ExternalKey> ExternalReplication<K> {
    /// A replication for `schema` (the game's record layout) with `config`.
    pub fn new(schema: SnapshotSchema, config: ExternalConfig) -> Result<Self, ExternalError> {
        config.validate()?;
        let classes = if config.classes.is_empty() {
            vec![ExternalClass::default()]
        } else {
            config.classes.clone()
        };
        let mut grid = InterestGrid::default();
        grid.reset(config.cell_m);
        Ok(Self {
            config,
            classes,
            schema,
            grid,
            rows: Vec::new(),
            row_keys: Vec::new(),
            slot_of: FastMap::default(),
            free: Vec::new(),
            world_slots: BTreeSet::new(),
            clients: Vec::new(),
            records: RecordCache::default(),
            vis_mask: Vec::new(),
            vis_lists: Vec::new(),
            send_workers: 0,
            timings: ExternalSendTimings::default(),
            join: JoinPacing::default(),
            join_wave: JoinWaveStats::default(),
            byte_window: None,
            profiles: BTreeMap::new(),
            charge_class: Vec::new(),
            encode_budget_ns: 0,
            encode_report: crate::encode_jobs::EncodeJobReport::default(),
            slow_seat_policy: crate::slow_seat::SlowSeatPolicy::default(),
        })
    }

    /// Replaces the host-side slow-seat graceful degradation policy (ADR-17190).
    pub fn set_slow_seat_policy(&mut self, policy: crate::slow_seat::SlowSeatPolicy) {
        self.slow_seat_policy = policy;
    }

    /// The active host-side slow-seat degradation policy (ADR-17190).
    #[must_use]
    pub fn slow_seat_policy(&self) -> crate::slow_seat::SlowSeatPolicy {
        self.slow_seat_policy
    }

    /// Feeds transport-layer health signals for `peer` into its slow-seat tracker (ADR-17190).
    pub fn update_seat_transport(
        &mut self,
        peer: PeerId,
        sample: crate::slow_seat::SeatTransportSample,
    ) -> Result<(), ExternalError> {
        self.client_mut(peer)?.slow_seat.update_transport(sample);
        Ok(())
    }

    /// Current per-seat health and degradation snapshot for `peer` (ADR-17190).
    #[must_use]
    pub fn seat_health(&self, peer: PeerId) -> Option<crate::slow_seat::SeatHealth> {
        self.client(peer)
            .map(|c| c.slow_seat.health(&self.slow_seat_policy))
    }

    /// Sets how joining clients are sent their first state (ADR-16369; [`JoinPacing::default`]:
    /// a 55 KiB/s cap and deflate level 1). Takes effect from the next send, for every client
    /// still joining; a client past its join window is not affected. Error
    /// [`ExternalError::InvalidConfig`] (nothing changes) for settings out of range.
    pub fn set_join_pacing(&mut self, join: JoinPacing) -> Result<(), ExternalError> {
        join.validate()?;
        self.join = join;
        Ok(())
    }

    /// The join settings.
    pub fn join_pacing(&self) -> JoinPacing {
        self.join
    }

    /// Whether `peer` is still in its join window (`None` for an unknown client).
    pub fn is_joining(&self, peer: PeerId) -> Option<bool> {
        self.client(peer).map(|c| c.join.active)
    }

    /// The settings.
    pub fn config(&self) -> &ExternalConfig {
        &self.config
    }

    /// The record schema.
    pub fn schema(&self) -> &SnapshotSchema {
        &self.schema
    }

    /// How many entities are indexed.
    pub fn entity_count(&self) -> usize {
        self.slot_of.len()
    }

    /// Adds an entity or moves it (and changes its class). Call it for every entity whose position
    /// or class changed since the last send.
    pub fn upsert(&mut self, key: K, position: Vec3, class: u16) -> Result<(), ExternalError> {
        if usize::from(class) >= self.classes.len() {
            return Err(ExternalError::UnknownClass {
                class,
                count: self.classes.len(),
            });
        }
        if !position.is_finite() {
            return Err(ExternalError::BadPosition);
        }
        let slot = match self.slot_of.get(&key) {
            Some(&slot) => slot,
            None => {
                let row = Row {
                    pos: position,
                    class,
                    cell: None,
                    alive: true,
                };
                let slot = if let Some(slot) = self.free.pop() {
                    if let Some(r) = self.rows.get_mut(slot as usize) {
                        *r = row;
                    }
                    if let Some(k) = self.row_keys.get_mut(slot as usize) {
                        *k = key;
                    }
                    slot
                } else {
                    self.rows.push(row);
                    self.row_keys.push(key);
                    (self.rows.len() - 1) as u32
                };
                // A new entity starts with no visibility rule, whatever the slot's last one was.
                if self.vis_mask.len() < self.rows.len() {
                    self.vis_mask.resize(self.rows.len(), u64::MAX);
                    self.vis_lists.resize_with(self.rows.len(), || None);
                }
                if let Some(m) = self.vis_mask.get_mut(slot as usize) {
                    *m = u64::MAX;
                }
                if let Some(l) = self.vis_lists.get_mut(slot as usize) {
                    *l = None;
                }
                self.slot_of.insert(key, slot);
                self.index(slot);
                return Ok(());
            }
        };
        let Some(row) = self.rows.get_mut(slot as usize) else {
            return Ok(());
        };
        let class_changed = row.class != class;
        row.pos = position;
        row.class = class;
        if class_changed {
            self.unindex(slot);
            self.index(slot);
            return Ok(());
        }
        let Some(row) = self.rows.get(slot as usize) else {
            return Ok(());
        };
        if let Some((band, cell)) = row.cell {
            let now = self.grid.cell_of(position);
            if now != cell {
                self.grid.remove_at((band, cell), slot);
                self.grid.insert_at((band, now), slot);
                if let Some(row) = self.rows.get_mut(slot as usize) {
                    row.cell = Some((band, now));
                }
            }
        }
        Ok(())
    }

    /// Removes an entity; each client that holds it gets a remove record. Returns whether it existed.
    pub fn remove(&mut self, key: K) -> bool {
        let Some(slot) = self.slot_of.remove(&key) else {
            return false;
        };
        self.unindex(slot);
        if let Some(row) = self.rows.get_mut(slot as usize) {
            row.alive = false;
        }
        // The slot will be reused: no client may keep this entity's accumulator or tier state,
        // and the next entity in it must not inherit its visibility rule.
        for (_, client) in &mut self.clients {
            client.held.remove(&slot);
        }
        if let Some(m) = self.records.motion.get_mut(slot as usize) {
            *m = (Vec3::ZERO, u32::MAX, 0.0);
        }
        if let Some(m) = self.vis_mask.get_mut(slot as usize) {
            *m = u64::MAX;
        }
        if let Some(l) = self.vis_lists.get_mut(slot as usize) {
            *l = None;
        }
        self.free.push(slot);
        true
    }

    /// Sets an entity's visibility mask: a client sees it only when the client's mask
    /// ([`Self::set_client_mask`]) shares a bit with it. `u64::MAX` (the default) hides it from no
    /// client with a non-zero mask; `0` hides it from every client. Takes effect at the next send.
    /// Returns `false` (and stores nothing) when `key` is not indexed: call it after
    /// [`Self::upsert`]. The rule is dropped with the entity on [`Self::remove`].
    #[must_use = "a key that is not indexed stores no rule: the entity stays visible once upserted"]
    pub fn set_entity_mask(&mut self, key: K, mask: u64) -> bool {
        let Some(m) = self
            .slot_of
            .get(&key)
            .and_then(|&slot| self.vis_mask.get_mut(slot as usize))
        else {
            return false;
        };
        *m = mask;
        true
    }

    /// Sets (or with `None` clears) an entity's allow and deny lists ([`ExternalVisibility`]).
    /// Takes effect at the next send. Returns `false` (and stores nothing) when `key` is not
    /// indexed: call it after [`Self::upsert`]. The rule is dropped with the entity on
    /// [`Self::remove`].
    #[must_use = "a key that is not indexed stores no rule: the entity stays visible once upserted"]
    pub fn set_entity_visibility(&mut self, key: K, lists: Option<ExternalVisibility>) -> bool {
        let Some(l) = self
            .slot_of
            .get(&key)
            .and_then(|&slot| self.vis_lists.get_mut(slot as usize))
        else {
            return false;
        };
        *l = lists;
        true
    }

    /// Sets a client's visibility mask (`u64::MAX` by default): the client sees an entity only
    /// when the entity's mask ([`Self::set_entity_mask`]) shares a bit with it. Takes effect at the
    /// next send.
    pub fn set_client_mask(&mut self, peer: PeerId, mask: u64) -> Result<(), ExternalError> {
        self.client_mut(peer)?.mask = mask;
        Ok(())
    }

    /// Whether `peer` may see `key` under the visibility rule the next send applies (the masks,
    /// the lists, then `source`'s [`ExternalSource::visible`]); relevance is not checked. `false`
    /// for an unknown client or key. Gate the game's own per-client messages about an entity
    /// (events, sounds, chat) on it to keep them under the snapshot stream's rule.
    pub fn is_visible<S: ExternalSource<K>>(&self, peer: PeerId, key: K, source: &S) -> bool {
        let (Some(client), Some(&slot)) = (self.client(peer), self.slot_of.get(&key)) else {
            return false;
        };
        let mask = self.vis_mask.get(slot as usize).copied().unwrap_or(u64::MAX);
        let lists = self.vis_lists.get(slot as usize).and_then(Option::as_ref);
        stored_visible(mask, lists, client.mask, peer) && source.visible(key, peer)
    }

    fn index(&mut self, slot: u32) {
        let Some(row) = self.rows.get(slot as usize) else {
            return;
        };
        let class = self.classes.get(usize::from(row.class)).map(|c| c.relevance);
        match class {
            Some(RelevanceShape::Spatial { radius, .. }) => {
                let at = (self.grid.band_of(radius), self.grid.cell_of(row.pos));
                self.grid.insert_at(at, slot);
                if let Some(row) = self.rows.get_mut(slot as usize) {
                    row.cell = Some(at);
                }
            }
            Some(RelevanceShape::World) | None => {
                self.world_slots.insert(slot);
            }
        }
    }

    fn unindex(&mut self, slot: u32) {
        let Some(row) = self.rows.get_mut(slot as usize) else {
            return;
        };
        if let Some(at) = row.cell.take() {
            self.grid.remove_at(at, slot);
        }
        self.world_slots.remove(&slot);
    }

    /// Adds a client. Its first packet is a full snapshot of what is relevant to it.
    pub fn add_client(&mut self, peer: PeerId) -> Result<(), ExternalError> {
        let _span = tracing::trace_span!("regia_net::external_add_client").entered();
        let Err(at) = self.client_index(peer) else {
            return Err(ExternalError::DuplicateClient(peer));
        };
        let encoder = SnapshotEncoder::with_capacity(self.schema.clone(), self.config.baseline_capacity);
        self.clients.insert(at, (peer, Client::new(encoder)));
        self.open_profile(peer);
        Ok(())
    }

    /// Removes a client. Returns whether it existed.
    pub fn remove_client(&mut self, peer: PeerId) -> bool {
        self.drop_profile(peer);
        match self.client_index(peer) {
            Ok(at) => {
                self.clients.remove(at);
                true
            }
            Err(_) => false,
        }
    }

    /// The clients, in id order.
    pub fn clients(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.clients.iter().map(|(peer, _)| *peer)
    }

    /// Where `peer` sits in the sorted client list, or where it would be inserted.
    fn client_index(&self, peer: PeerId) -> Result<usize, usize> {
        self.clients.binary_search_by_key(&peer, |(p, _)| *p)
    }

    fn client(&self, peer: PeerId) -> Option<&Client> {
        let at = self.client_index(peer).ok()?;
        self.clients.get(at).map(|(_, c)| c)
    }

    fn client_mut(&mut self, peer: PeerId) -> Result<&mut Client, ExternalError> {
        let at = self
            .client_index(peer)
            .map_err(|_| ExternalError::UnknownClient(peer))?;
        self.clients
            .get_mut(at)
            .map(|(_, c)| c)
            .ok_or(ExternalError::UnknownClient(peer))
    }

    /// Sets a client's viewpoints (its camera, its avatar, a spectated player). Without one, only
    /// world-relevant entities are relevant to it.
    pub fn set_viewpoints(&mut self, peer: PeerId, viewpoints: &[Vec3]) -> Result<(), ExternalError> {
        let client = self.client_mut(peer)?;
        client.viewpoints.clear();
        client
            .viewpoints
            .extend(viewpoints.iter().copied().filter(|v| v.is_finite()));
        Ok(())
    }

    /// The rate the client declared, bytes per second: it lowers the project's rate (not below
    /// [`MIN_CLIENT_RATE`]), never raises it. `None` clears it.
    pub fn set_declared_rate(&mut self, peer: PeerId, rate: Option<u32>) -> Result<(), ExternalError> {
        self.client_mut(peer)?.declared_rate = rate;
        Ok(())
    }

    /// The congestion controller's allowance for the client, bytes per second (spec 120 § 4.2 item
    /// 9): the budget is `min(project rate, declared rate, allowance)`, not below
    /// [`MIN_CLIENT_RATE`]. `None` (the default) leaves the static rate.
    pub fn set_allowance(&mut self, peer: PeerId, allowance: Option<u32>) -> Result<(), ExternalError> {
        self.client_mut(peer)?.allowance = allowance;
        Ok(())
    }

    /// Lets a send carry several packets to the client while records are left over and budget
    /// remains (ADR-16291). Off by default. Turn it on only for a client whose decoder reads merged
    /// baselines (flag bit 2 of the [`SnapshotEncoder`] format: every [`ExternalInterpolator`] of
    /// this version on); an older decoder refuses those packets. Hosts carry the capability in
    /// their own handshake. A send whose records fit one packet is unchanged either way.
    pub fn set_multi_datagram(&mut self, peer: PeerId, enabled: bool) -> Result<(), ExternalError> {
        self.client_mut(peer)?.multi = enabled;
        Ok(())
    }

    /// The client's own entities (its avatar, its units): under [`ExternalBudgetOrder::Deferral`]
    /// their changed records bypass the byte budget and the rate tiers. Replaces the earlier set.
    pub fn set_owned(&mut self, peer: PeerId, keys: &[K]) -> Result<(), ExternalError> {
        let client = self.client_mut(peer)?;
        client.owned.clear();
        client.owned.extend(keys.iter().map(|k| k.net_id()));
        client.owned.sort_unstable();
        client.owned.dedup();
        Ok(())
    }

    /// The client's view direction (+Y up; only its ground-plane part counts): under
    /// [`ExternalBudgetOrder::Deferral`] entities in front of it rank higher. `None` clears it.
    pub fn set_facing(&mut self, peer: PeerId, facing: Option<Vec3>) -> Result<(), ExternalError> {
        self.client_mut(peer)?.facing = facing.filter(|f| f.is_finite());
        Ok(())
    }

    /// The client's downstream cap: the budget's rate is at most [`DownstreamCap::state_rate`].
    /// `None` (the default) clears it.
    pub fn set_downstream_cap(
        &mut self,
        peer: PeerId,
        cap: Option<DownstreamCap>,
    ) -> Result<(), ExternalError> {
        self.client_mut(peer)?.downstream = cap;
        Ok(())
    }

    /// Takes an acknowledgement (the client's [`ExternalInterpolator::ack`]). Its applied packets
    /// always count; its baseline is ignored (and counted) when older than the newest one taken or
    /// no longer in the encoder's ring.
    pub fn ack(&mut self, peer: PeerId, ack: ExternalAck) -> Result<(), ExternalError> {
        let client = self.client_mut(peer)?;
        client.receipts.take(&ack);
        // The client holds its whole relevant state once it applied every packet of a complete
        // send (one packet, or each datagram of a multi-datagram send).
        let join = &mut client.join;
        if join.active
            && let Some(at) = join
                .complete
                .iter()
                .find(|(seqs, _)| {
                    seqs.iter()
                        .all(|s| client.receipts.delivery(*s) == Delivery::Applied)
                })
                .map(|(_, at)| *at)
        {
            join.first_state_ticks = join.first_send.map(|first| at.wrapping_sub(first));
            join.end();
        }
        let seq = ack.baseline;
        let newer = client.ack.is_none_or(|held| seq_newer(seq.0, held.0));
        if newer && client.encoder.has_baseline(seq) {
            client.ack = Some(seq);
            if let Some(&(_, sent_tick)) = client.sends.iter().find(|(s, _)| *s == seq) {
                client.acked_tick = Some(sent_tick);
            }
            client.counters.acks += 1;
        } else {
            client.counters.stale_acks += 1;
        }
        Ok(())
    }

    /// A client's counters.
    pub fn counters(&self, peer: PeerId) -> Option<ExternalClientCounters> {
        self.client(peer).map(|c| c.counters)
    }

    /// The keys a client holds (relevant to it at the last send), sorted.
    pub fn relevant(&self, peer: PeerId) -> Vec<K> {
        let Some(client) = self.client(peer) else {
            return Vec::new();
        };
        let mut keys: Vec<K> = client
            .held
            .keys()
            .filter_map(|slot| {
                let alive = self.rows.get(*slot as usize).is_some_and(|r| r.alive);
                self.row_keys.get(*slot as usize).filter(|_| alive).copied()
            })
            .collect();
        keys.sort_unstable();
        keys
    }

    /// Takes `bytes` the game sent to `peer` outside [`Self::send_tick`] (spawn events, chat, a
    /// reliable message in its own frame) from that client's byte budget (ADR-16219). The next
    /// sends then have that much less room, so the budget defers more entity records; it never
    /// culls one: a relevant entity stays held and its priority keeps growing until it is sent.
    ///
    /// A debt is repaid at the client's per-send budget, one send at a time, with no state packet
    /// while the budget is below a packet header. The debt is clamped at
    /// [`MAX_CHARGE_DEBT_SENDS`] sends of budget; the bytes past the clamp are counted in
    /// [`ExternalClientCounters::charge_clamped_bytes`] and not taken. Charging zero bytes does
    /// nothing. Error [`ExternalError::UnknownClient`] for a client never added or already
    /// removed (nothing is charged; a client added again under the same id starts with no debt).
    pub fn charge_bytes(&mut self, peer: PeerId, bytes: usize) -> Result<(), ExternalError> {
        let send_hz = self.config.tick_hz / f64::from(self.config.send_every_ticks);
        let project = self.config.rate;
        let client = self.client_mut(peer)?;
        if bytes == 0 {
            return Ok(());
        }
        let per_send = f64::from(client.rate(project)) / send_hz;
        // `tick_budget` spends at most one send of saved budget, so a larger carry is not room.
        let after = client.carry.min(per_send) - bytes as f64;
        // A debt older than this charge (a rate that fell since) is kept as it is.
        let floor = (-f64::from(MAX_CHARGE_DEBT_SENDS) * per_send).min(client.carry);
        client.carry = after.max(floor);
        let c = &mut client.counters;
        c.charged_bytes = c.charged_bytes.saturating_add(bytes as u64);
        c.charge_clamped_bytes = c
            .charge_clamped_bytes
            .saturating_add((floor - after).max(0.0).round() as u64);
        Ok(())
    }

    /// Fills `out` (cleared first) with the clients, in id order, to which an entity of `class`
    /// at `position` would be relevant at the next send (ADR-16219): every client for a
    /// world-relevant class; for a spatial class, the clients for which the band query around
    /// one of its viewpoints visits the point's grid cell and whose nearest viewpoint is within
    /// the class radius. This is the send loop's own test (the grid of [`crate::interest`],
    /// [`spatial_limit`]), so an event sent to these clients reaches exactly the clients that a
    /// new entity at that point would reach.
    ///
    /// A point has no history, so it gets the entry radius: hysteresis widens the radius only
    /// for an entity a client already holds. To keep a follow-up message (a projectile's end)
    /// with the clients that got the first one, remember those clients instead of asking again.
    ///
    /// It does not allocate when `out` has room for every client. Errors
    /// [`ExternalError::UnknownClass`] and [`ExternalError::BadPosition`] (non-finite).
    pub fn relevant_clients(
        &self,
        position: Vec3,
        class: u16,
        out: &mut Vec<PeerId>,
    ) -> Result<(), ExternalError> {
        out.clear();
        let Some(class) = self.classes.get(usize::from(class)) else {
            return Err(ExternalError::UnknownClass {
                class,
                count: self.classes.len(),
            });
        };
        if !position.is_finite() {
            return Err(ExternalError::BadPosition);
        }
        match class.relevance {
            RelevanceShape::World => out.extend(self.clients.iter().map(|(peer, _)| *peer)),
            RelevanceShape::Spatial { radius, hysteresis } => {
                let limit = spatial_limit(radius, hysteresis, false);
                for (peer, client) in &self.clients {
                    let found = client
                        .viewpoints
                        .iter()
                        .any(|vp| self.grid.reaches(*vp, radius, position));
                    let near = client
                        .viewpoints
                        .iter()
                        .map(|vp| position.distance(*vp))
                        .min_by(f32::total_cmp)
                        .is_some_and(|d| d <= limit);
                    if found && near {
                        out.push(*peer);
                    }
                }
            }
        }
        Ok(())
    }

    /// The tier the client's last send put an entity in (`None` if the client does not hold it).
    pub fn tier_of(&self, peer: PeerId, key: K) -> Option<RateTier> {
        let slot = self.slot_of.get(&key)?;
        self.client(peer)?.held.get(slot).map(|h| h.tier)
    }

    /// The stats snapshot for hosts and agents.
    pub fn stats(&self) -> ExternalStats {
        ExternalStats {
            join_wave: JoinWaveStats {
                joiners_pending: self.clients.iter().filter(|(_, c)| c.join.active).count(),
                ..self.join_wave
            },
            entities: self.slot_of.len(),
            band_radii_m: self.grid.band_radii().collect(),
            clients: self
                .clients
                .iter()
                .map(|(peer, c)| ExternalClientStats {
                    peer: peer.0,
                    rate: c.rate(self.config.rate),
                    ack: c.ack.map(|s| s.0),
                    counters: c.counters,
                    join: ExternalJoinStats {
                        joining: c.join.active,
                        busiest_second_bytes: c.join.busiest_second,
                        first_state_ticks: c.join.first_state_ticks,
                        packets: c.join.packets,
                        deflated_packets: c.join.deflated_packets,
                        raw_bytes: c.join.raw_bytes,
                        wire_bytes: c.join.wire_bytes,
                        deflate_ratio: if c.join.wire_bytes == 0 {
                            1.0
                        } else {
                            (c.join.raw_bytes as f64 / c.join.wire_bytes as f64) as f32
                        },
                    },
                    seat_health: c.slow_seat.health(&self.slow_seat_policy),
                })
                .collect(),
        }
    }

    /// Publishes [`Self::stats`] as `label`'s newest snapshot in `into`, taken at `tick`
    /// (`net.external_stats`, ADR-8892); see [`NetExternalStats::publish`] for the label cap.
    pub fn publish_stats(&self, label: &str, tick: NetTick, into: &mut NetExternalStats) -> bool {
        let stats = self.stats();
        let profile = self.profile_snapshot();
        if !into.publish(label, tick, stats) {
            return false;
        }
        match profile {
            Some(snapshot) => into.store_byte_profile(label, snapshot),
            None => into.clear_byte_profile(label),
        }
        true
    }

    /// Runs one tick: on a send tick (`tick % send_every_ticks == 0`) encodes one packet per client
    /// (several for a client with [`ExternalReplication::set_multi_datagram`]) into `out`
    /// (appended); on other ticks does nothing. A client whose budget cannot hold a
    /// packet header this tick gets no packet (its budget carries).
    ///
    /// Clients are packed one after another on the calling thread; [`Self::send_tick_parallel`]
    /// produces the same packets and state with the per-client work spread over the compute pool.
    /// When a client's world would not encode (more entities than the codec carries, a record that
    /// does not match the schema, two keys on one wire id), the clients before it are sent, that
    /// client's error is returned and the clients after it are left untouched.
    pub fn send_tick<S: ExternalSource<K>>(
        &mut self,
        tick: NetTick,
        source: &S,
        out: &mut Vec<ExternalPacket>,
    ) -> Result<(), ExternalError> {
        self.join_wave = JoinWaveStats::default();
        if !tick.0.is_multiple_of(self.config.send_every_ticks) {
            return Ok(());
        }
        let _span = tracing::trace_span!("regia_net::external_send", clients = self.clients.len()).entered();
        self.send(tick, source, out, 1).0
    }

    /// [`Self::send_tick`] with the per-client work run as jobs on the compute pool
    /// (`regia_core::tasks`), for many clients.
    ///
    /// One send runs in four phases: each client's relevance (a job per client, reading the shared
    /// index and its own held set only); on the calling thread, in client id order then candidate
    /// order, the game's calls: each relevant entity's [`ExternalSource::priority`] for the client
    /// and, once per send tick, its [`ExternalSource::record`], quantized once into the wire keys
    /// every client's encode reads; each client's ranking (accumulators, rate tiers, offer or
    /// defer, budget) and encode (a job per client, mutating only that client); and publication of
    /// the packets into `out` in client id order. The game is called exactly as by
    /// [`Self::send_tick`] (so the source needs no `Sync`), no job reads another client's state,
    /// and every job's result equals the serial one, so the packets, their bytes, the counters and
    /// the encoder baselines are identical to a serial send for any worker count
    /// ([`Self::set_send_workers`]).
    ///
    /// Errors match too: the game-call phase checks each client's world the way its encode will
    /// and stops at the first client that would fail; the clients before it are sent, that
    /// client's error is returned and the clients after it are left untouched.
    pub fn send_tick_parallel<S: ExternalSource<K>>(
        &mut self,
        tick: NetTick,
        source: &S,
        out: &mut Vec<ExternalPacket>,
    ) -> Result<(), ExternalError> {
        self.join_wave = JoinWaveStats::default();
        if !tick.0.is_multiple_of(self.config.send_every_ticks) {
            return Ok(());
        }
        let _span =
            tracing::trace_span!("regia_net::external_send_parallel", clients = self.clients.len()).entered();
        let workers = self.send_workers();
        let (result, timings) = self.send(tick, source, out, workers);
        self.timings = timings;
        result
    }

    /// How many workers [`Self::send_tick_parallel`] spreads the clients over: `0` (the default)
    /// uses one per compute-pool thread, `1` runs every job on the calling thread. The output does
    /// not depend on it.
    pub fn set_send_workers(&mut self, workers: usize) {
        self.send_workers = workers;
    }

    /// The worker count [`Self::send_tick_parallel`] uses (the setting, or the compute pool's
    /// thread count when the setting is 0).
    pub fn send_workers(&self) -> usize {
        if self.send_workers > 0 {
            self.send_workers
        } else {
            regia_core::tasks::ComputePool::get().thread_num().max(1)
        }
    }

    /// Phase times of the last [`Self::send_tick_parallel`] (all zero before the first).
    pub fn last_send_timings(&self) -> ExternalSendTimings {
        self.timings
    }

    /// Wait budget of the ranking and encode jobs, in nanoseconds (ADR-16441).
    ///
    /// `0` (the default) is unlimited. A positive budget still runs every job: a job whose wait
    /// from the start of that phase has already met the budget is counted in
    /// [`crate::encode_jobs::EncodeJobReport::over_budget`] and is not skipped, so the packets
    /// stay the serial bytes.
    pub fn set_encode_budget_ns(&mut self, budget_ns: u64) {
        self.encode_budget_ns = budget_ns;
    }

    /// The budget [`Self::set_encode_budget_ns`] stored.
    #[must_use]
    pub fn encode_budget_ns(&self) -> u64 {
        self.encode_budget_ns
    }

    /// Ranking and encode jobs of the last send tick (empty before the first send tick).
    #[must_use]
    pub fn encode_jobs(&self) -> &crate::encode_jobs::EncodeJobReport {
        &self.encode_report
    }

    /// Publishes [`Self::encode_jobs`] as `label`'s newest snapshot in `into`, taken at `tick`
    /// (`net.encode_jobs`, ADR-16441). See [`crate::encode_jobs::NetEncodeJobs::publish`] for the
    /// label cap.
    pub fn publish_encode_jobs(
        &self,
        label: &str,
        tick: NetTick,
        into: &mut crate::encode_jobs::NetEncodeJobs,
    ) -> bool {
        into.publish(label, tick, self.encode_report.clone())
    }

    fn send_hz(&self) -> f64 {
        self.config.tick_hz / f64::from(self.config.send_every_ticks)
    }

    /// One send tick's four phases (see [`Self::send_tick_parallel`]) with the per-client jobs on
    /// `workers` workers (`1`: all on the calling thread), and the phases' wall times.
    fn send<S: ExternalSource<K>>(
        &mut self,
        tick: NetTick,
        source: &S,
        out: &mut Vec<ExternalPacket>,
        workers: usize,
    ) -> (Result<(), ExternalError>, ExternalSendTimings) {
        let start = std::time::Instant::now();
        self.records.begin(self.rows.len());
        self.records.speeds = matches!(self.config.budget_order, ExternalBudgetOrder::Deferral(_));
        let send_hz = self.send_hz();
        // The clients leave `self` for the send so each can be borrowed mutably next to the shared
        // state (moving the Vec does not allocate).
        let mut clients = std::mem::take(&mut self.clients);
        let ctx = SendCtx {
            tick,
            send_hz,
            config: &self.config,
            classes: &self.classes,
            rows: &self.rows,
            grid: &self.grid,
            world_slots: &self.world_slots,
            join: self.join,
            second_ticks: ticks_for(self.config.tick_hz, 1.0),
            join_max_ticks: ticks_for(self.config.tick_hz, self.join.max_window_s),
            batches: (self.byte_window.is_none()
                && clients.iter().filter(|(_, c)| c.join.active).nth(1).is_some())
            .then(join_batch::Batches::default),
            profile_fields: self.byte_window.map(|_| self.schema.field_count()),
            slow_seat_policy: self.slow_seat_policy,
        };

        // Relevance: each job writes only its client's scratch, so a client after a failing one
        // is not changed by it.
        {
            let _span = tracing::trace_span!("regia_net::external_relevance").entered();
            let _relevance = run_jobs(&mut clients, workers, 0, |_, client| {
                client.job_ns = 0;
                client.result = None;
                client.join.encoded_full = false;
                client.packets.clear();
                relevance_pass(&ctx, client);
            });
        }
        let relevance_done = std::time::Instant::now();

        // The game's calls, in client order, stopping at the first client whose encode would fail
        // (it is still ranked, as a serial send ranks it before its encode fails).
        let mut limit = clients.len();
        {
            let _span = tracing::trace_span!("regia_net::external_records").entered();
            let gather_world = GatherWorld {
                schema: &self.schema,
                tick,
                row_keys: &self.row_keys,
                vis_mask: &self.vis_mask,
                vis_lists: &self.vis_lists,
            };
            for (at, (peer, client)) in clients.iter_mut().enumerate() {
                let gathered = self.records.gather(&gather_world, *peer, source, client);
                self.records
                    .track_motion(&self.rows, tick, self.config.tick_hz, client);
                if let Err(error) = gathered {
                    client.result = Some(Err(error));
                    limit = at + 1;
                    break;
                }
            }
        }
        let records_done = std::time::Instant::now();

        // Ranking and encode: every client up to and including a failing one.
        let jobs = clients.get_mut(..limit).unwrap_or_default();
        let encode_budget_ns = self.encode_budget_ns;
        let encode_report = {
            let _span = tracing::trace_span!("regia_net::external_delta_jobs", jobs = jobs.len()).entered();
            let records = &self.records;
            run_jobs(jobs, workers, encode_budget_ns, |peer, client| {
                delta_job(&ctx, peer, client, records)
            })
        };
        let delta_done = std::time::Instant::now();

        // Publication in client id order.
        let mut result = Ok(());
        let mut job_ns = 0u64;
        {
            let _span = tracing::trace_span!("regia_net::external_publish").entered();
            for (peer, client) in clients.iter_mut() {
                job_ns = job_ns.saturating_add(client.job_ns);
                let ended = client.result.take();
                if result.is_ok() && ended.is_some() {
                    if client.join.active {
                        let join = &mut client.join;
                        self.join_wave.full_snapshots_encoded += usize::from(join.encoded_full);
                        let delay = if client.profile_skipped {
                            let since = *join.waiting_since.get_or_insert(tick.0);
                            u64::from(tick.0.wrapping_sub(since)) + u64::from(self.config.send_every_ticks)
                        } else {
                            join.waiting_since
                                .take()
                                .map_or(0, |since| u64::from(tick.0.wrapping_sub(since)))
                        };
                        self.join_wave.pacing_delay_ticks = self.join_wave.pacing_delay_ticks.max(delay);
                    }
                    if self.byte_window.is_some() {
                        if client.profile_skipped {
                            self.note_budget_skip(*peer);
                        } else {
                            self.note_client_packets(*peer, client);
                        }
                    }
                    out.extend(client.packets.drain(..).map(|(seq, bytes)| ExternalPacket {
                        peer: *peer,
                        seq,
                        bytes,
                    }));
                    if let Some(Err(error)) = ended {
                        result = Err(error);
                    }
                }
            }
        }
        self.clients = clients;
        self.encode_report = encode_report;
        let done = std::time::Instant::now();
        let ns = |from: std::time::Instant, to: std::time::Instant| {
            u64::try_from(to.duration_since(from).as_nanos()).unwrap_or(u64::MAX)
        };
        let timings = ExternalSendTimings {
            workers: u32::try_from(workers).unwrap_or(u32::MAX),
            jobs: u32::try_from(limit).unwrap_or(u32::MAX),
            relevance_ns: ns(start, relevance_done),
            records_ns: ns(relevance_done, records_done),
            delta_ns: ns(records_done, delta_done),
            job_ns,
            publish_ns: ns(delta_done, done),
            total_ns: ns(start, done),
        };
        (result, timings)
    }
}

/// Phase times of the last [`ExternalReplication::send_tick_parallel`], nanoseconds of wall time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ExternalSendTimings {
    /// Workers the jobs were spread over.
    pub workers: u32,
    /// Clients whose ranking and encode job ran (every client unless one's encode would fail).
    pub jobs: u32,
    /// The relevance jobs, start to finish.
    pub relevance_ns: u64,
    /// The game's calls on the calling thread: each relevant entity's priority per client, and its
    /// record once, quantized into the shared wire keys.
    pub records_ns: u64,
    /// The ranking and encode jobs (accumulators, tiers, packing, encode), start to finish.
    pub delta_ns: u64,
    /// The relevance and delta jobs' own times, summed over clients (above the two elapsed times
    /// when jobs overlap).
    pub job_ns: u64,
    /// Publishing the packets in client order.
    pub publish_ns: u64,
    /// The whole send.
    pub total_ns: u64,
}

/// Per slot: an entity's record for the current send tick, written at most once per tick, and its
/// wire keys, quantized once for every client's encode.
#[derive(Debug, Default)]
struct RecordCache {
    /// The tick each slot's record was written at.
    tick: Vec<u32>,
    records: Vec<Vec<FieldValue>>,
    hashes: Vec<u64>,
    /// Per slot: the record's wire keys (or why it has none), set when the record is written.
    keys: SharedKeys,
    /// This send tick's records by id (written with the records): a second slot under one id
    /// sets `dup_seen`, and only then does the game-call phase scan each client for a duplicate id.
    // det-scan: allow(hash_iteration): lookup only, never iterated
    tick_ids: FastMap<NetId, u32>,
    dup_seen: bool,
    /// Reused per send: one client's ids, for the duplicate scan.
    dup_scratch: Vec<NetId>,
    /// Per slot: the position and tick of the last send tick it was gathered at, and the speed
    /// between the last two (deferral order).
    motion: Vec<(Vec3, u32, f32)>,
    /// Whether the game-call phase asks the game for each kept entity's speed (deferral order).
    speeds: bool,
}

/// Shared read-only tables passed into [`RecordCache::gather`] for one send tick.
struct GatherWorld<'a, K> {
    schema: &'a SnapshotSchema,
    tick: NetTick,
    row_keys: &'a [K],
    vis_mask: &'a [u64],
    vis_lists: &'a [Option<ExternalVisibility>],
}

impl RecordCache {
    /// Starts a send tick over `slots` slots.
    fn begin(&mut self, slots: usize) {
        if self.tick.len() < slots {
            self.tick.resize(slots, u32::MAX);
            self.records.resize_with(slots, Vec::new);
            self.hashes.resize(slots, 0);
            self.motion.resize(slots, (Vec3::ZERO, u32::MAX, 0.0));
        }
        self.tick_ids.clear();
        self.dup_seen = false;
    }

    /// The game-call phase of one client (after [`relevance_pass`]): visibility filtering, the
    /// game priority and id of each kept step, the record of each entity not yet written this send
    /// tick, then the encoder's own checks, made here so that a world it would reject stops the
    /// send tick before any later client is touched: the entity count and each record's keys in
    /// candidate order, then a duplicate id (the smallest, as the encoder's id-sorted scan finds
    /// it).
    fn gather<K: ExternalKey, S: ExternalSource<K>>(
        &mut self,
        world: &GatherWorld<'_, K>,
        peer: PeerId,
        source: &S,
        client: &mut Client,
    ) -> Result<(), ExternalError> {
        let mut kept = 0usize;
        let mut hidden = 0u32;
        for step in &mut client.steps {
            if step.kind != StepKind::Keep {
                continue;
            }
            let slot = step.slot as usize;
            let Some(&key) = world.row_keys.get(slot) else {
                step.kind = StepKind::Skip;
                continue;
            };
            // The visibility filter (module docs): a hidden entity leaves the client's held set
            // now (no hysteresis) and gets no priority, record or budget; its absence from the
            // client's world makes the codec remove it from any baseline that holds it.
            let mask = world.vis_mask.get(slot).copied().unwrap_or(u64::MAX);
            let lists = world.vis_lists.get(slot).and_then(Option::as_ref);
            if !(stored_visible(mask, lists, client.mask, peer) && source.visible(key, peer)) {
                step.kind = StepKind::Drop;
                hidden += 1;
                continue;
            }
            let game = source.priority(key, peer, step.distance);
            step.game = if game.is_finite() { game.max(0.0) } else { 0.0 };
            step.speed = if self.speeds {
                source.speed(key).filter(|v| v.is_finite())
            } else {
                None
            };
            let id = key.net_id();
            step.id = id;
            let (Some(stamp), Some(rec), Some(hash)) = (
                self.tick.get_mut(slot),
                self.records.get_mut(slot),
                self.hashes.get_mut(slot),
            ) else {
                step.kind = StepKind::Skip;
                continue;
            };
            if *stamp != world.tick.0 {
                rec.clear();
                source.record(key, rec);
                *hash = record_hash(world.schema, rec);
                self.keys.set(world.schema, slot, id, rec);
                *stamp = world.tick.0;
                // Each slot is written once per send tick: a second slot under one id is a
                // duplicate some client may hold.
                if self.tick_ids.insert(id, step.slot).is_some() {
                    self.dup_seen = true;
                }
            }
            kept += 1;
        }
        client.counters.hidden = hidden;
        let kept_rows = client
            .steps
            .iter()
            .filter(|s| s.kind == StepKind::Keep)
            .map(|s| (s.slot, s.id));
        check_keyed_rows(kept, kept_rows, &self.keys)
            .map_err(|error| ExternalError::Encode { peer, error })?;
        // Every record this client holds is written by now: without a second slot under one id
        // this tick, it cannot hold a duplicate.
        if self.dup_seen {
            self.dup_scratch.clear();
            self.dup_scratch.extend(
                client
                    .steps
                    .iter()
                    .filter(|s| s.kind == StepKind::Keep)
                    .map(|s| s.id),
            );
            self.dup_scratch.sort_unstable();
            for pair in self.dup_scratch.windows(2) {
                if let [a, b] = *pair
                    && a == b
                {
                    return Err(ExternalError::Encode {
                        peer,
                        error: SnapshotError::DuplicateEntity(a),
                    });
                }
            }
        }
        Ok(())
    }

    /// Updates the motion of each slot `client` keeps that was not yet updated this send tick:
    /// the speed between this send tick's position and the previous one's (`remove` resets the
    /// slot, so a key in a reused slot starts at speed 0).
    fn track_motion(&mut self, rows: &[Row], tick: NetTick, tick_hz: f64, client: &Client) {
        for step in &client.steps {
            if step.kind != StepKind::Keep {
                continue;
            }
            let (Some(row), Some(motion)) = (
                rows.get(step.slot as usize),
                self.motion.get_mut(step.slot as usize),
            ) else {
                continue;
            };
            let (pos, last, _) = *motion;
            if last == tick.0 {
                continue;
            }
            let dt = tick.0.wrapping_sub(last);
            let speed = if last == u32::MAX || dt > 1 << 30 {
                0.0
            } else {
                row.pos.distance(pos) * (tick_hz as f32) / dt as f32
            };
            *motion = (row.pos, tick.0, if speed.is_finite() { speed } else { 0.0 });
        }
    }
}

/// The shared, read-only state the per-client jobs read (no game type, so the jobs run on any
/// thread whatever the key and source types).
struct SendCtx<'a> {
    tick: NetTick,
    send_hz: f64,
    config: &'a ExternalConfig,
    classes: &'a [ExternalClass],
    rows: &'a [Row],
    grid: &'a InterestGrid,
    world_slots: &'a BTreeSet<u32>,
    join: JoinPacing,
    /// Ticks in one second, rounded up: the join cap's sliding window.
    second_ticks: u32,
    /// Ticks in [`JoinPacing::max_window_s`], rounded up.
    join_max_ticks: u32,
    /// Only for simultaneous joins. Byte profiling runs each encoder with its own bit sink.
    batches: Option<join_batch::Batches>,
    /// Schema field count when byte profiling is on, `None` when off.
    profile_fields: Option<usize>,
    /// Active slow-seat degradation policy (ADR-17190).
    slow_seat_policy: crate::slow_seat::SlowSeatPolicy,
}

/// Ticks in `seconds` at `tick_hz`, rounded up (at least 1).
fn ticks_for(tick_hz: f64, seconds: f64) -> u32 {
    let ticks = (tick_hz * seconds).ceil();
    if ticks >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        (ticks as u32).max(1)
    }
}

/// The relevance job of one client: its candidates (the grid around each viewpoint, what it
/// holds, to test against the widened radius, and the world-relevant entities) and one step per
/// candidate it keeps or drops. Reads shared state only; writes only the client's scratch.
fn relevance_pass(ctx: &SendCtx<'_>, client: &mut Client) {
    let Client {
        viewpoints,
        held,
        cand,
        steps,
        ..
    } = client;
    cand.clear();
    for vp in viewpoints.iter() {
        ctx.grid.query_bands(*vp, |s| cand.push(s));
    }
    cand.extend(held.keys().copied());
    cand.extend(ctx.world_slots.iter().copied());
    cand.sort_unstable();
    cand.dedup();
    steps.clear();
    for &slot in cand.iter() {
        let Some(row) = ctx.rows.get(slot as usize).filter(|r| r.alive) else {
            steps.push(Step::drop(slot));
            continue;
        };
        let Some(class) = ctx.classes.get(usize::from(row.class)) else {
            continue;
        };
        let distance = viewpoints
            .iter()
            .map(|vp| row.pos.distance(*vp))
            .min_by(f32::total_cmp);
        if let RelevanceShape::Spatial { radius, hysteresis } = class.relevance {
            let was_in = held.contains_key(&slot);
            if !distance.is_some_and(|d| d <= spatial_limit(radius, hysteresis, was_in)) {
                if was_in {
                    steps.push(Step::drop(slot));
                }
                continue;
            }
        }
        steps.push(Step {
            slot,
            kind: StepKind::Keep,
            class: row.class,
            distance,
            game: 0.0,
            id: NetId(0),
            speed: None,
        });
    }
}

/// The ranking and encode job of one client: [`pack_client`], then [`encode_client`] unless the
/// game-call phase already gave the client its error; the outcome goes to `client.result`, the
/// packets to `client.packets`.
fn delta_job(ctx: &SendCtx<'_>, peer: PeerId, client: &mut Client, records: &RecordCache) {
    let _ = client.slow_seat.observe_send_tick(
        &ctx.slow_seat_policy,
        ctx.tick.0,
        client.acked_tick,
        ctx.config.tick_hz,
        ctx.config.send_every_ticks,
    );
    let has_drops = client.steps.iter().any(|s| s.kind == StepKind::Drop);
    if client.result.is_none()
        && !client.join.active
        && !has_drops
        && client.slow_seat.should_coalesce_this_send(&ctx.slow_seat_policy)
    {
        client.counters.last_bytes = 0;
        client.profile_skipped = true;
        client.result = Some(Ok(()));
        return;
    }
    pack_client(ctx, records, client);
    if client.result.is_none() {
        let result = encode_client(ctx, peer, client, &records.keys, &records.hashes);
        let sent = client.counters.last_bytes;
        if result.is_ok() && client.join.active && sent > 0 {
            client.join.record_send(ctx.tick.0, sent, ctx.second_ticks);
        }
        client.result = Some(result);
    }
}

/// Runs `job` once per client through [`crate::encode_jobs::run_ordered`] and adds each job's
/// work time to that client's `job_ns`. `budget_ns` of `0` does not mark a job over budget.
fn run_jobs<F>(
    clients: &mut [(PeerId, Client)],
    workers: usize,
    budget_ns: u64,
    job: F,
) -> crate::encode_jobs::EncodeJobReport
where
    F: Fn(PeerId, &mut Client) + Send + Sync,
{
    let (_results, report) =
        crate::encode_jobs::run_ordered(clients, workers, budget_ns, |_index, (peer, client)| {
            job(*peer, client);
        });
    for sample in &report.samples {
        if let Some((_, client)) = clients.get_mut(sample.index as usize) {
            client.job_ns = client.job_ns.saturating_add(sample.work_ns);
        }
    }
    report
}

/// The ranking of one client, over its steps in candidate order: what it holds, each held entity's
/// accumulator and tier, offer or defer (see the module docs), the encode's entity list and this
/// send's budget.
fn pack_client(ctx: &SendCtx<'_>, records: &RecordCache, client: &mut Client) {
    let _span = tracing::trace_span!("regia_net::external_rank_client").entered();
    let tick = ctx.tick;
    let deferral = match &ctx.config.budget_order {
        ExternalBudgetOrder::Deferral(order) => Some(order),
        ExternalBudgetOrder::Priority => None,
    };
    let slow = client.slow_seat.decision(&ctx.slow_seat_policy);
    {
        let Client {
            held: holds,
            receipts,
            counters,
            entities,
            ids,
            defer,
            force,
            steps,
            owned,
            viewpoints,
            facing,
            in_flight,
            bypass,
            ..
        } = &mut *client;
        entities.clear();
        ids.clear();
        defer.clear();
        force.clear();
        in_flight.clear();
        *bypass = 0;
        for step in steps.iter() {
            let slot = step.slot;
            match step.kind {
                StepKind::Drop => {
                    holds.remove(&slot);
                    continue;
                }
                StepKind::Skip => continue,
                StepKind::Keep => {}
            }
            let (Some(class), Some(&hash)) = (
                ctx.classes.get(usize::from(step.class)),
                records.hashes.get(slot as usize),
            ) else {
                continue;
            };
            let distance = step.distance;
            let radius = match class.relevance {
                RelevanceShape::Spatial { radius, .. } => Some(radius),
                RelevanceShape::World => None,
            };
            let gain = step.game * priority_gain(class.priority, radius, distance, false, true, false, 1.0);
            let tier = match (&class.rate_tiers, distance) {
                (Some(t), Some(d)) => t.tier(d),
                _ => RateTier::Near,
            };
            let id = step.id;
            let held = holds.entry(slot).or_insert(Held {
                acc: 0.0,
                last_sent: None,
                sent: None,
                tier,
                applied: None,
                since: tick.0,
                defer_tier: u8::MAX,
            });
            held.acc = (held.acc + gain).min(f32::MAX);
            held.tier = tier;
            let since = held.last_sent.map(|t| tick.0.wrapping_sub(t));
            let forced = class
                .max_interval_ticks
                .is_some_and(|m| since.is_none_or(|d| d >= m));
            let delivery = held.sent.map(|(seq, _)| receipts.delivery(seq));
            if delivery == Some(Delivery::Applied) {
                held.applied = held.last_sent.or(held.applied);
            }
            let is_owned = deferral.is_some() && owned.binary_search(&id).is_ok();
            // Offer or defer (see the module docs).
            let offer = match held.sent {
                _ if forced => true,
                None => true,
                Some((_, sent_hash)) if sent_hash == hash => delivery == Some(Delivery::Lost),
                // The deferral order's own entities skip the rate tiers.
                Some(_) if is_owned => true,
                Some(_) => {
                    let waits = match (&class.rate_tiers, since) {
                        (Some(tiers), Some(since)) => {
                            since
                                < tiers
                                    .interval_ticks(tier, ctx.config.send_every_ticks, ctx.config.tick_hz)
                                    .saturating_mul(slow.send_interval_scale)
                        }
                        _ => false,
                    };
                    counters.tier_held += u64::from(waits);
                    !waits
                }
            };
            if offer {
                force.push(id);
            } else {
                defer.push(id);
            }
            // The codec packs by descending priority. Default order: the accumulator's bits order
            // like the accumulator for non-negative values; forced records rank first.
            held.defer_tier = u8::MAX;
            let priority = if forced {
                u32::MAX
            } else if let Some(order) = deferral {
                if !offer {
                    0
                } else if is_owned || held.sent.is_none() {
                    *bypass += 1;
                    held.defer_tier = 0;
                    u32::MAX
                } else {
                    // Overdue counts from the newest send, so a just-sent overdue entity leaves
                    // the top tier while its record is in flight; a lost send counts from the
                    // newest applied record again. Overdue entities rank by the applied record's
                    // age.
                    let acked = tick.0.wrapping_sub(held.applied.unwrap_or(held.since));
                    let wait = match (delivery, since) {
                        (Some(Delivery::Lost), _) | (_, None) => acked,
                        (_, Some(since)) => since,
                    };
                    let t = tier_of(order, wait, delivery == Some(Delivery::InFlight));
                    let p = match t {
                        DeferTier::Overdue => tier_priority(t, acked as f32),
                        _ => {
                            let wait_s = wait.max(1) as f32 / ctx.config.tick_hz as f32;
                            let tracked = records.motion.get(slot as usize).map_or(0.0, |m| m.2);
                            let speed = step.speed.unwrap_or(tracked);
                            let pos = ctx.rows.get(slot as usize).map_or(Vec3::ZERO, |r| r.pos);
                            let to = viewpoints
                                .iter()
                                .map(|vp| pos - *vp)
                                .min_by(|a, b| a.length().total_cmp(&b.length()));
                            tier_priority(t, drift_score(order, wait_s, speed, distance, to, *facing))
                        }
                    };
                    if t == DeferTier::InFlight {
                        in_flight.push((p, entities.len(), slot));
                    }
                    held.defer_tier = match t {
                        DeferTier::Overdue => 1,
                        DeferTier::InFlight => 2,
                        DeferTier::Normal => 3,
                        DeferTier::Spill => 4,
                    };
                    p
                }
            } else {
                held.acc.max(0.0).to_bits().min(u32::MAX - 1)
            };
            entities.push(KeyedEntity {
                id,
                priority,
                row: slot,
            });
            ids.push((id, slot));
        }
        ids.sort_unstable();
        defer.sort_unstable();
        force.sort_unstable();
    }
    let rate = slow.effective_rate(client.rate(ctx.config.rate), ctx.slow_seat_policy.min_rate_bytes);
    let rate_budget = tick_budget(rate, ctx.send_hz, 1.0, client.carry, 0).bytes;
    let join = &mut client.join;
    if join.active
        && join
            .first_send
            .is_some_and(|first| tick.0.wrapping_sub(first) >= ctx.join_max_ticks)
    {
        join.end();
    }
    // The join cap: what the client's sends in the second before this one left of it. A client
    // past its join window, or a cap of 0, keeps the rate budget exactly.
    let join_room = if join.active && ctx.join.cap_bytes_per_s > 0 {
        let used = join.recent_bytes(tick.0, ctx.second_ticks);
        Some(u64::from(ctx.join.cap_bytes_per_s).saturating_sub(used))
    } else {
        None
    };
    let budget = match join_room {
        Some(room) => rate_budget.min(room as f64),
        None => rate_budget,
    };
    let max_packet = ctx.config.max_packet_bytes;
    let mut first_budget = (budget.max(0.0).floor() as usize).min(max_packet);
    if let Some(order) = deferral {
        // Own and new entities bypass the rate budget: while the client is not in debt, the first
        // packet may grow to hold them (up to one datagram and whatever remains of the join cap);
        // the overspend is paid back by later sends.
        let bypass_bytes =
            (PACKET_OVERHEAD_ESTIMATE + client.bypass as f64 * client.record_cost).ceil() as usize;
        let bypass_cap = match join_room {
            Some(room) => max_packet.min(usize::try_from(room).unwrap_or(usize::MAX)),
            None => max_packet,
        };
        if client.bypass > 0 && client.carry >= 0.0 {
            first_budget = first_budget.max(bypass_bytes.min(bypass_cap));
        }
        // In-flight entities past their share of the room the bypass leaves in the whole send drop
        // to the spill tier: packed after the normal tier, never withheld.
        let send_budget = if client.multi {
            (budget.max(0.0).floor() as usize)
                .min(max_packet.saturating_mul(MAX_DATAGRAMS_PER_SEND as usize))
                .max(first_budget)
        } else {
            first_budget
        };
        let room = send_budget.saturating_sub(bypass_bytes) as f64;
        let share = (room * f64::from(order.in_flight_share) / client.record_cost.max(1.0)).floor() as usize;
        if client.in_flight.len() > share {
            client
                .in_flight
                .sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            for &(p, at, slot) in client.in_flight.iter().skip(share) {
                if let Some(e) = client.entities.get_mut(at) {
                    // Keep the in-tier score (drift) under the spill tier.
                    e.priority = (p & ((1 << 29) - 1)) | ((DeferTier::Spill as u32) << 29);
                }
                if let Some(held) = client.held.get_mut(&slot) {
                    held.defer_tier = 4;
                }
            }
        }
    }
    client.counters.last_budget = first_budget as u32;
    client.counters.relevant = client.held.len() as u32;
    client.budget = budget;
    client.rate_budget = rate_budget;
    client.packet_budget = first_budget;
}

/// Encodes one ranked client's packets against the shared wire keys into `client.packets` and
/// updates its counters, carry and held entries. No packet: the budget could not hold a packet
/// header (it carries to the next send).
///
/// A client with [`ExternalReplication::set_multi_datagram`] gets further packets of the same send
/// while records are left over and budget remains (ADR-16291): each names the same baseline,
/// withholds what the earlier ones carry, and deltas against the merged baseline (the other packets
/// of the acknowledged packet's send the client applied). A later packet cannot fail where the
/// first succeeded (the same entities pass the same checks, and each budget stays within
/// `max_packet_bytes`); if one did, the packets before it are kept, as a serial send publishes them
/// before it returns the error.
fn encode_client(
    ctx: &SendCtx<'_>,
    peer: PeerId,
    client: &mut Client,
    keys: &SharedKeys,
    record_hashes: &[u64],
) -> Result<(), ExternalError> {
    let tick = ctx.tick;
    let max_packet_bytes = ctx.config.max_packet_bytes;
    let deflate_level = ctx.join.deflate_level;
    let profile_fields = ctx.profile_fields;
    let _span = tracing::trace_span!("regia_net::external_encode_client").entered();
    let budget = client.budget;
    // Deflate only a joining client's packets: every other client's bytes stay as encoded.
    let deflate_level = if client.join.active { deflate_level } else { 0 };
    client.packets.clear();
    client.merge.clear();
    client.withhold.clear();
    client.profile_skipped = false;
    if profile_fields.is_some() {
        client.profile_spare.append(&mut client.profile_packets);
    }
    if client.multi
        && let Some(base) = client.ack
        && let Some(&(_, group)) = client.sends.iter().find(|(seq, _)| *seq == base)
    {
        for &(seq, at) in &client.sends {
            if at == group
                && seq != base
                && client.merge.len() < MAX_MERGED_BASELINES
                && client.receipts.delivery(seq) == Delivery::Applied
                && client.encoder.has_baseline(seq)
            {
                client.merge.push(seq);
            }
        }
    }
    let batch = if client.join.active
        && let Some(batches) = &ctx.batches
    {
        batches.for_client(client)
    } else {
        client.join.history = None;
        None
    };
    let mut shared = batch
        .as_ref()
        .map(|b| b.packets.lock().unwrap_or_else(|e| e.into_inner()));
    let mut sent = 0usize;
    let mut datagrams = 0u32;
    // Whether the send's last packet left nothing out: a later datagram withholds only what the
    // earlier ones carry, so the send as a whole then carried every offered record.
    let mut last_complete = false;
    loop {
        let packet_budget = if datagrams == 0 {
            client.packet_budget
        } else {
            ((budget - sent as f64).max(0.0).floor() as usize).min(max_packet_bytes)
        };
        let mut charge = profile_fields.map(|nfields| {
            let mut charge = client.profile_spare.pop().unwrap_or_default();
            charge.reset(nfields);
            charge
        });
        let cached = shared
            .as_ref()
            .and_then(|packets| packets.get(datagrams as usize));
        let encoded = if let Some(packet) = cached {
            client.encoder.accept_baseline(&packet.baseline, &packet.report);
            Ok((packet.wire.clone(), packet.report.clone()))
        } else if let Some(charge) = charge.as_mut() {
            client.encoder.encode_keyed_profiled(
                EncodeTarget {
                    tick,
                    ack: client.ack,
                    budget_bytes: packet_budget,
                },
                KeyedInput {
                    entities: &client.entities,
                    table: keys,
                },
                RecordSelection {
                    defer: &client.defer,
                    force: &client.force,
                },
                SiblingPlan {
                    merge: &client.merge,
                    withhold: &client.withhold,
                },
                &mut EncodeBitSink {
                    field_bits: charge.field_bits.as_mut_slice(),
                    field_records: charge.field_records.as_mut_slice(),
                    record_header_bits: &mut charge.header_bits,
                    included_record_bits: &mut charge.included_bits,
                    records: &mut charge.records,
                },
            )
        } else {
            client.encoder.encode_keyed(
                tick,
                KeyedInput {
                    entities: &client.entities,
                    table: keys,
                },
                client.ack,
                packet_budget,
                RecordSelection {
                    defer: &client.defer,
                    force: &client.force,
                },
                SiblingPlan {
                    merge: &client.merge,
                    withhold: &client.withhold,
                },
            )
        };
        if encoded.is_err() {
            // No packet to charge: the account goes back for the next send.
            client.profile_spare.extend(charge.take());
        }
        let (bytes, report) = match encoded {
            Ok(done) => done,
            Err(SnapshotError::BudgetTooSmall { .. }) if datagrams > 0 => break,
            Err(SnapshotError::BudgetTooSmall { .. }) => {
                client.carry = client.rate_budget;
                client.counters.budget_skips += 1;
                client.counters.last_bytes = 0;
                client.profile_skipped = true;
                return Ok(());
            }
            Err(error) => return Err(ExternalError::Encode { peer, error }),
        };
        // Deflate shrinks the packet without changing what it carries: the raw packet already
        // fits the budget, so the deflated one does too, and the rest of the budget counts the
        // bytes on the wire.
        let raw_len = report.bytes;
        let mut bytes = bytes;
        if cached.is_none() {
            if datagrams == 0 && report.is_full {
                client.join.encoded_full = true;
            }
            if let Some(deflated) = deflate_packet(&bytes, deflate_level) {
                bytes = deflated;
            }
            if let Some(packets) = &mut shared
                && let Some(baseline) = client.encoder.encoded_baseline()
            {
                packets.push(join_batch::Packet {
                    wire: bytes.clone(),
                    report: report.clone(),
                    baseline,
                });
            }
        }
        if client.join.active {
            let join = &mut client.join;
            join.packets += 1;
            join.deflated_packets += u64::from(bytes.len() < raw_len);
            join.raw_bytes += raw_len as u64;
            join.wire_bytes += bytes.len() as u64;
        }
        last_complete = report.omitted.is_empty();
        sent += bytes.len();
        datagrams += 1;
        if !report.included.is_empty() {
            let per = (bytes.len() as f64 - PACKET_OVERHEAD_ESTIMATE).max(1.0) / report.included.len() as f64;
            client.record_cost += (per - client.record_cost) / 8.0;
        }
        let c = &mut client.counters;
        c.packets += 1;
        c.bytes += bytes.len() as u64;
        c.full_packets += u64::from(report.is_full);
        c.merged_baselines += u64::from(!report.is_full && !client.merge.is_empty());
        c.records += report.included.len() as u64;
        c.omitted += report.omitted.len() as u64;
        for id in &report.included {
            let Ok(at) = client.ids.binary_search_by_key(id, |(i, _)| *i) else {
                // A remove record.
                continue;
            };
            let Some(&(_, slot)) = client.ids.get(at) else {
                continue;
            };
            if let Some(held) = client.held.get_mut(&slot) {
                held.acc = 0.0;
                held.last_sent = Some(tick.0);
                held.sent = record_hashes.get(slot as usize).map(|h| (report.seq, *h));
                if let Some(n) = c.tier_sent.get_mut(held.tier as usize) {
                    *n += 1;
                }
                if let Some(n) = c.defer_sent.get_mut(usize::from(held.defer_tier)) {
                    *n += 1;
                }
            }
        }
        if client.sends.len() >= client.encoder.capacity() {
            client.sends.pop_front();
        }
        client.sends.push_back((report.seq, tick.0));
        let more = client.multi
            && !report.omitted.is_empty()
            && datagrams < MAX_DATAGRAMS_PER_SEND
            && budget - sent as f64 >= MIN_EXTRA_DATAGRAM_BYTES as f64;
        if let Some(mut charge) = charge {
            charge.packet_bytes = bytes.len() as u32;
            client.profile_packets.push(charge);
        }
        client.packets.push((report.seq, bytes));
        if !more {
            break;
        }
        client.withhold.extend_from_slice(&report.included);
        client.withhold.sort_unstable();
    }
    if client.join.active && last_complete {
        let seqs = client.packets.iter().map(|(seq, _)| *seq).collect();
        client.join.complete.push_back((seqs, tick.0));
        while client.join.complete.len() > client.encoder.capacity() {
            client.join.complete.pop_front();
        }
    }
    // A bypass overspend is a debt of at most one datagram.
    client.carry = (client.rate_budget - sent as f64).max(-(max_packet_bytes as f64));
    client.counters.last_bytes = sent as u32;
    client.counters.multi_sends += u64::from(datagrams > 1);
    Ok(())
}

/// Bytes of a packet that are not records (outer header, codec header), for the deferral order's
/// per-record cost estimate.
const PACKET_OVERHEAD_ESTIMATE: f64 = 16.0;

/// The per-record cost estimate before a client's first packet, bytes.
const INITIAL_RECORD_COST: f64 = 12.0;

/// Settings of an [`ExternalInterpolator`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InterpolatorConfig {
    /// How far behind the newest received tick playback runs, in ticks (covers jitter and a lost
    /// packet or two; about two send intervals plus the jitter).
    pub delay_ticks: f64,
    /// Samples kept per entity.
    pub max_samples: usize,
    /// How far past the newest received tick playback may run before it holds, in ticks.
    pub max_ahead_ticks: f64,
    /// A playback lag beyond this many ticks jumps forward instead of catching up.
    pub snap_ticks: f64,
}

impl Default for InterpolatorConfig {
    fn default() -> Self {
        Self {
            delay_ticks: 6.0,
            max_samples: 8,
            max_ahead_ticks: 2.0,
            snap_ticks: 30.0,
        }
    }
}

/// Counters of an [`ExternalInterpolator`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct InterpolatorCounters {
    /// Packets decoded.
    pub packets: u64,
    /// Packets that failed to decode (dropped).
    pub decode_errors: u64,
    /// Packets older than the newest decoded one (kept as baselines, no samples).
    pub late: u64,
    /// Entity samples taken.
    pub samples: u64,
    /// Forward playback jumps (the lag passed `snap_ticks`).
    pub snaps: u64,
    /// Packets refused after [`ExternalInterpolator::reset_stream`] as belonging to the previous
    /// server's stream ([`ExternalError::StaleStream`]).
    pub stale: u64,
    /// Stream resets ([`ExternalInterpolator::reset_stream`] calls).
    pub resets: u64,
}

/// What one received packet changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalReceived {
    /// The packet's sequence.
    pub seq: Seq,
    /// The packet's tick.
    pub tick: NetTick,
    /// Entities added.
    pub added: usize,
    /// Entities updated.
    pub updated: usize,
    /// Entities removed: the packet's remove records, plus, on a complete packet, the tracked
    /// entities its world lacks (with those held from before
    /// [`ExternalInterpolator::reset_stream`]).
    pub removed: usize,
    /// The packet was older than the newest decoded one.
    pub late: bool,
}

/// The received states of one entity, oldest first.
#[derive(Debug, Clone, Default)]
struct Track {
    samples: VecDeque<(u32, Vec<FieldValue>)>,
}

/// The client side of [`ExternalReplication`] (spec 120 § 8.6): decodes packets, names the
/// acknowledgement to send back, and interpolates each entity between its received states.
///
/// Only the records a packet carries become samples (an entity the server deferred or left out of
/// a packet keeps its last sample), so the shown state never steps back to an older baseline.
/// Playback runs `delay_ticks` behind the newest received tick and never moves backward: it
/// catches up 5 % faster or slower than real time and jumps forward only past `snap_ticks`.
#[derive(Debug)]
pub struct ExternalInterpolator<K: ExternalKey> {
    decoder: SnapshotDecoder,
    config: InterpolatorConfig,
    tracks: BTreeMap<NetId, Track>,
    newest: Option<u32>,
    playback: Option<f64>,
    /// The newest packet applied, and bit `i`: packet `applied - 1 - i` was applied too.
    applied: Option<(Seq, u64)>,
    counters: InterpolatorCounters,
    /// Per schema field: whether an `F32` field is an angle in radians (blended the short way
    /// around the circle). Empty until [`ExternalInterpolator::set_angle_fields`].
    angles: Vec<bool>,
    /// Set by [`ExternalInterpolator::reset_stream`] until a packet starts the new stream.
    awaiting_stream: bool,
    /// Entities held from before the last stream reset that the new stream has not shown yet.
    /// Each leaves once a new-stream packet holds it, or is dropped at the first complete
    /// new-stream packet that lacks it.
    carried: BTreeSet<NetId>,
    /// Contact-lead drawn pose blending configuration (ADR-17379).
    lead_config: ContactLeadConfig,
    /// Per-entity contact-lead states. Empty for all unled entities so normal interpolation is
    /// untouched and bit-identical.
    leads: BTreeMap<NetId, contact_lead::LeadEntry>,
    /// Cumulative and live contact-lead counters.
    lead_stats: ContactLeadStats,
    /// Reusable buffer holding the interpolated pose while `sample_with` blends toward a predicted
    /// pose (no per-frame allocation once sized to the schema).
    lead_scratch: Vec<FieldValue>,
    /// Schema field index used to measure position separation in meters for the blend-out speed
    /// cap. Defaults to the first `Vec3Quantised` field in the schema.
    position_field: Option<usize>,
    _key: PhantomData<K>,
}

impl<K: ExternalKey> ExternalInterpolator<K> {
    /// An interpolator for `schema` (the server's).
    pub fn new(schema: SnapshotSchema, config: InterpolatorConfig) -> Self {
        let position_field = schema
            .fields()
            .iter()
            .position(|f| matches!(f.kind, FieldKind::Vec3Quantised { .. }));
        Self {
            decoder: SnapshotDecoder::new(schema),
            config,
            tracks: BTreeMap::new(),
            newest: None,
            playback: None,
            applied: None,
            counters: InterpolatorCounters::default(),
            angles: Vec::new(),
            awaiting_stream: false,
            carried: BTreeSet::new(),
            lead_config: ContactLeadConfig::default(),
            leads: BTreeMap::new(),
            lead_stats: ContactLeadStats::default(),
            lead_scratch: Vec::new(),
            position_field,
            _key: PhantomData,
        }
    }

    /// Sets the contact-lead blending parameters used by [`Self::lead`] and [`Self::sample_with`]
    /// (ADR-17379). Refused (leaving existing settings unchanged) if any parameter is invalid.
    pub fn set_contact_lead_config(&mut self, config: ContactLeadConfig) -> Result<(), ExternalError> {
        config.validate()?;
        self.lead_config = config;
        Ok(())
    }

    /// The active contact-lead blending configuration.
    pub fn contact_lead_config(&self) -> ContactLeadConfig {
        self.lead_config
    }

    /// Names the schema field holding entity position (`Vec3Quantised`), used to enforce
    /// [`ContactLeadConfig::max_correction_speed_mps`] during blend-out. Defaults to the first
    /// `Vec3Quantised` field in the schema; `None` disables position-distance speed capping and
    /// decays blend-out weight by [`ContactLeadConfig::blend_out_half_life_ms`] alone.
    pub fn set_position_field(&mut self, field: Option<usize>) -> Result<(), ExternalError> {
        if let Some(i) = field {
            let schema = self.decoder.schema();
            match schema.field(i).map(|f| &f.kind) {
                Some(FieldKind::Vec3Quantised { .. }) => {}
                Some(kind) => {
                    return Err(ExternalError::InvalidConfig {
                        field: "position_field",
                        message: format!("field {i} is a {} field, not a Vec3Quantised", kind.name()),
                    });
                }
                None => {
                    return Err(ExternalError::InvalidConfig {
                        field: "position_field",
                        message: format!("field {i} is past the schema's {} fields", schema.fields().len()),
                    });
                }
            }
        }
        self.position_field = field;
        Ok(())
    }

    /// The schema field index used to measure position separation during contact-lead blend-out.
    pub fn position_field(&self) -> Option<usize> {
        self.position_field
    }

    /// Sets the target contact-lead weight for remote entity `key` (`0.0` = interpolated past,
    /// `1.0` = predicted pose at the local entity's render tick; ADR-17379).
    ///
    /// Call this only for remote entities in (or approaching) contact with a locally predicted
    /// entity; every other entity stays unled and bit-identical to [`Self::sample_view`].
    ///
    /// - **Going in** (`weight > current`): when [`ContactLeadConfig::blend_in_ticks`] is `0.0`
    ///   (default), the effective weight follows `weight` immediately so a continuous ramp from
    ///   [`contact_approach_weight`] applies on the same frame with no lag; when positive,
    ///   [`Self::advance`] slews upward at `dt_ticks / blend_in_ticks`.
    /// - **Coming out** (`weight < current`): the effective weight does **not** jump down here;
    ///   [`Self::advance`] decays it continuously over
    ///   [`ContactLeadConfig::blend_out_half_life_ms`] capped by
    ///   [`ContactLeadConfig::max_correction_speed_mps`].
    ///
    /// Non-finite or negative weights count as `0.0`; finite weights above `1.0` clamp to `1.0`.
    pub fn lead(&mut self, key: K, weight: f32) {
        let target = contact_lead::sanitize_weight(weight);
        let id = key.net_id();
        let immediate_in = self.lead_config.blend_in_ticks <= 0.0;
        if let Some(entry) = self.leads.get_mut(&id) {
            entry.target = target;
            if target > entry.weight && immediate_in {
                entry.weight = target;
                entry.prev_weight = target;
                entry.last_step_ms = 0.0;
            }
        } else if target > 0.0 {
            self.leads
                .insert(id, contact_lead::LeadEntry::new(target, immediate_in));
            self.lead_stats.lead_entries += 1;
        } else {
            return;
        }
        self.refresh_lead_gauges();
    }

    /// Begins smooth blend-out for `key` back to the interpolated buffer (equivalent to
    /// `lead(key, 0.0)`). Never pops the drawn pose.
    pub fn clear_lead(&mut self, key: K) {
        self.lead(key, 0.0);
    }

    /// Updates the full active contact-lead set in one call: applies `lead(key, weight)` for each
    /// entry in `entries`, and sets target `0.0` (smooth blend-out) for any previously led entity
    /// not present in `entries`.
    pub fn set_leads(&mut self, entries: impl IntoIterator<Item = (K, f32)>) {
        let mut seen: BTreeSet<NetId> = BTreeSet::new();
        for (key, weight) in entries {
            let target = contact_lead::sanitize_weight(weight);
            if target > 0.0 {
                seen.insert(key.net_id());
            }
            self.lead(key, target);
        }
        for (id, entry) in &mut self.leads {
            if !seen.contains(id) {
                entry.target = 0.0;
            }
        }
        self.refresh_lead_gauges();
    }

    /// Current effective (blended) contact-lead weight for `key` in `[0.0, 1.0]`. Returns `0.0`
    /// when `key` is unled.
    pub fn lead_weight(&self, key: K) -> f32 {
        self.leads.get(&key.net_id()).map_or(0.0, |e| e.weight)
    }

    /// Current target contact-lead weight for `key` in `[0.0, 1.0]`. Returns `0.0` when `key` is
    /// unled.
    pub fn lead_target(&self, key: K) -> f32 {
        self.leads.get(&key.net_id()).map_or(0.0, |e| e.target)
    }

    /// Distance in meters between `key`'s interpolated position and its position in
    /// `predicted_pose`: how far behind its predicted pose the entity is drawn at weight `0.0`.
    /// Feed it to [`contact_approach_weight`]. Call it after [`Self::advance`], in the frame that
    /// samples. `None` when the client does not hold `key`, no position field is set, or either
    /// position is missing or not finite.
    pub fn lag_offset_m(&mut self, key: K, predicted_pose: &[FieldValue]) -> Option<f32> {
        let mut scratch = std::mem::take(&mut self.lead_scratch);
        let held = self.sample_view_by_id(key.net_id(), &mut scratch);
        let offset = held.and_then(|_| {
            contact_lead::field_position_distance(&scratch, predicted_pose, self.position_field)
        });
        self.lead_scratch = scratch;
        offset
    }

    /// Contact-lead blending counters and live gauges.
    pub fn contact_lead_stats(&self) -> ContactLeadStats {
        self.lead_stats
    }

    /// Per-entity report of every currently active contact-led entity, sorted by `net_id`.
    pub fn contact_lead_entities(&self) -> Vec<ContactLeadEntityReport> {
        self.leads
            .iter()
            .map(|(id, entry)| ContactLeadEntityReport {
                net_id: id.0,
                weight: entry.weight,
                target: entry.target,
                drawn_tick: entry.last_drawn_tick,
                interp_tick: entry.last_interp_tick,
                predicted_tick: entry.last_predicted_tick,
            })
            .collect()
    }

    /// Point-in-time contact-lead snapshot (config, stats, active entities).
    pub fn contact_lead_snapshot(&self) -> ContactLeadSnapshot {
        ContactLeadSnapshot {
            config: self.lead_config,
            stats: self.lead_stats,
            entities: self.contact_lead_entities(),
        }
    }

    /// Publishes [`Self::contact_lead_snapshot`] into `published` under `label` for the
    /// `net.drawn_contact` agent method.
    pub fn publish_contact_lead_stats(
        &self,
        label: &str,
        tick: NetTick,
        published: &mut NetContactLeadStats,
    ) -> bool {
        published.publish(label, tick, self.contact_lead_snapshot())
    }

    fn refresh_lead_gauges(&mut self) {
        self.lead_stats.active_entities = self.leads.len() as u32;
        self.lead_stats.max_active_weight = self.leads.values().map(|e| e.weight).fold(0.0_f32, f32::max);
    }

    /// Marks the schema fields at `fields` as angles in radians: [`ExternalInterpolator::sample`]
    /// blends them the short way around the circle and wraps the result into `[-π, π)`, so a
    /// heading crossing ±π between two samples turns through 180° instead of sweeping back through
    /// 0°. Replaces any earlier set; an empty slice makes every float linear again (the default).
    /// Refused (and nothing changes) when an index is not a `Float` field of the schema.
    pub fn set_angle_fields(&mut self, fields: &[usize]) -> Result<(), ExternalError> {
        let schema = self.decoder.schema();
        let mut angles = vec![false; schema.fields().len()];
        for &i in fields {
            match schema.field(i).map(|f| &f.kind) {
                Some(FieldKind::Float { .. }) => {
                    if let Some(a) = angles.get_mut(i) {
                        *a = true;
                    }
                }
                Some(kind) => {
                    return Err(ExternalError::InvalidConfig {
                        field: "angle_fields",
                        message: format!("field {i} is a {} field, not a float", kind.name()),
                    });
                }
                None => {
                    return Err(ExternalError::InvalidConfig {
                        field: "angle_fields",
                        message: format!("field {i} is past the schema's {} fields", angles.len()),
                    });
                }
            }
        }
        if !angles.contains(&true) {
            angles.clear();
        }
        self.angles = angles;
        Ok(())
    }

    /// The schema fields blended as angles, ascending.
    pub fn angle_fields(&self) -> Vec<usize> {
        self.angles
            .iter()
            .enumerate()
            .filter_map(|(i, a)| a.then_some(i))
            .collect()
    }

    /// Starts over on a new server's stream, keeping what is shown. Call it when the client
    /// switches to a different server: after a host migration (the promoted successor's
    /// [`ExternalReplication`] numbers its packets from 1 again), or a reconnect to a new server
    /// process.
    ///
    /// Forgets every baseline, the acknowledged sequence ([`ExternalInterpolator::ack`] is `None`
    /// until the new stream's first packet) and the playback clock (the new server's ticks may
    /// be lower). Each entity keeps its newest sample, so [`ExternalInterpolator::keys`],
    /// [`ExternalInterpolator::latest`] and [`ExternalInterpolator::sample`] go on showing it
    /// until the new stream updates it; one the new stream does not hold is dropped at the new
    /// stream's first complete packet (counted in [`ExternalReceived::removed`]).
    ///
    /// Until the new stream starts, only a packet that can start one is taken: a full packet
    /// numbered within the decoder's baseline capacity (a stream's first packets are full and
    /// numbered from 1). A delta, or a full packet numbered past that, is a previous-server packet
    /// still in flight and is refused with [`ExternalError::StaleStream`]; it becomes no baseline
    /// and changes nothing shown. Without a stream id on the wire, a previous-server full packet
    /// from that server's first [`SnapshotDecoder::capacity`] sequences cannot be told from the
    /// new stream's, so drop the previous server's connection before calling this (the hand-off
    /// does) and feed only the new connection's packets afterwards.
    pub fn reset_stream(&mut self) {
        self.decoder.reset();
        self.newest = None;
        self.playback = None;
        self.applied = None;
        self.awaiting_stream = true;
        self.leads.clear();
        self.refresh_lead_gauges();
        for (id, track) in &mut self.tracks {
            while track.samples.len() > 1 {
                track.samples.pop_front();
            }
            self.carried.insert(*id);
        }
        self.counters.resets += 1;
    }

    /// Whether [`ExternalInterpolator::reset_stream`] was called and no packet has started the new
    /// stream yet.
    pub fn awaiting_stream(&self) -> bool {
        self.awaiting_stream
    }

    /// Decodes one packet. A packet that fails to decode is dropped and counted; the stream
    /// recovers on a later packet. After [`ExternalInterpolator::reset_stream`], a packet that
    /// cannot start the new stream is refused with [`ExternalError::StaleStream`].
    ///
    /// A complete packet newer than every packet before it is the server's whole world for this
    /// client, so an entity it lacks is dropped even without a remove record. That covers an add
    /// that arrived after the server had already stopped sending the entity (it left relevance or
    /// became hidden while the add was in flight): the next delta was encoded against a baseline
    /// that never held it, so no remove could name it.
    pub fn receive(&mut self, packet: &[u8]) -> Result<ExternalReceived, ExternalError> {
        let _span = tracing::trace_span!("regia_net::external_receive").entered();
        let decoded = match self.decoder.decode(packet) {
            Ok(d) => d,
            Err(SnapshotError::BaselineMissing { .. }) if self.awaiting_stream => {
                // The decoder holds no baseline since the reset, so a delta can only be the
                // previous stream's.
                self.counters.stale += 1;
                return Err(ExternalError::StaleStream { seq: Seq(0) });
            }
            Err(e) => {
                self.counters.decode_errors += 1;
                return Err(ExternalError::Decode(e));
            }
        };
        if self.awaiting_stream {
            let fresh =
                decoded.is_full && usize::try_from(decoded.seq.0).is_ok_and(|s| s <= self.decoder.capacity());
            if !fresh {
                // Undo the packet: it must not become a baseline or the newest sequence.
                self.decoder.reset();
                self.counters.stale += 1;
                return Err(ExternalError::StaleStream { seq: decoded.seq });
            }
            self.awaiting_stream = false;
            // The held samples carry the previous server's ticks; place them just before the new
            // stream's first tick so the new samples append after them.
            let before = decoded.tick.0.saturating_sub(1);
            for track in self.tracks.values_mut() {
                for (tick, _) in &mut track.samples {
                    *tick = (*tick).min(before);
                }
            }
        }
        self.counters.packets += 1;
        let mut dropped = 0;
        if !self.carried.is_empty() {
            let entities = &decoded.snapshot.entities;
            let tracks = &mut self.tracks;
            self.carried.retain(|id| {
                if entities.binary_search_by_key(id, |e| e.id).is_ok() {
                    return false;
                }
                if decoded.complete {
                    if tracks.remove(id).is_some() {
                        dropped += 1;
                    }
                    return false;
                }
                true
            });
        }
        let late = self.newest.is_some_and(|n| decoded.tick.0 < n)
            || (decoded.added.is_empty()
                && decoded.updated.is_empty()
                && decoded.removed.is_empty()
                && self.decoder.last_seq() != Some(decoded.seq));
        if late {
            self.counters.late += 1;
        }
        let entities = &decoded.snapshot.entities;
        for id in decoded.added.iter().chain(&decoded.updated) {
            let Ok(at) = entities.binary_search_by_key(id, |e| e.id) else {
                continue;
            };
            let Some(entity) = entities.get(at) else {
                continue;
            };
            let track = self.tracks.entry(*id).or_default();
            if track.samples.back().is_some_and(|(t, _)| *t >= decoded.tick.0) {
                continue;
            }
            track.samples.push_back((decoded.tick.0, entity.fields.clone()));
            while track.samples.len() > self.config.max_samples.max(2) {
                track.samples.pop_front();
            }
            self.counters.samples += 1;
        }
        for id in &decoded.removed {
            self.tracks.remove(id);
            self.leads.remove(id);
        }
        // A complete packet's shown world is exactly what the server holds relevant to this
        // client. An entity added by a packet whose acknowledgment had not reached the server,
        // then removed, gets no remove record (the delta's baseline never held it), so it only
        // leaves the shown world: its track goes here. An incomplete packet may lack an entity
        // whose add the budget cut, so it drops nothing.
        if !late && decoded.complete {
            let before = self.tracks.len();
            self.tracks
                .retain(|id, _| entities.binary_search_by_key(id, |e| e.id).is_ok());
            self.leads.retain(|id, _| self.tracks.contains_key(id));
            dropped += before - self.tracks.len();
        }
        // Incomplete packets drop nothing, so their entities add up. Past the entity limit only the
        // shown world, which the decoder holds to it, stays.
        if self.tracks.len() > crate::snapshot_delta::MAX_ENTITIES {
            let shown = self.decoder.current().map_or(entities, |w| &w.entities);
            let before = self.tracks.len();
            self.tracks
                .retain(|id, _| shown.binary_search_by_key(id, |e| e.id).is_ok());
            self.leads.retain(|id, _| self.tracks.contains_key(id));
            dropped += before - self.tracks.len();
        }
        if !self.leads.is_empty() || self.lead_stats.active_entities > 0 {
            self.refresh_lead_gauges();
        }
        if !late {
            self.newest = Some(self.newest.map_or(decoded.tick.0, |n| n.max(decoded.tick.0)));
            let seq = decoded.seq;
            self.applied = Some(match self.applied {
                None => (seq, 0),
                Some((newest, bits)) if seq_newer(seq.0, newest.0) => {
                    let by = seq.0.wrapping_sub(newest.0);
                    let moved = if by > 64 {
                        0
                    } else {
                        ((bits << (by - 1)) << 1) | (1 << (by - 1))
                    };
                    (seq, moved)
                }
                Some(held) => held,
            });
        }
        Ok(ExternalReceived {
            seq: decoded.seq,
            tick: decoded.tick,
            added: decoded.added.len(),
            updated: decoded.updated.len(),
            removed: decoded.removed.len() + dropped,
            late,
        })
    }

    /// The acknowledgement to send to the server after each received packet (or each tick): the
    /// newest baseline held and the recent packets applied. `None` before the first packet.
    pub fn ack(&self) -> Option<ExternalAck> {
        let baseline = self.decoder.latest_baseline()?;
        let (applied, applied_bits) = self.applied?;
        Some(ExternalAck {
            baseline,
            applied,
            applied_bits,
        })
    }

    /// The codec's reconstructed world for the newest packet (quantized exactly as sent). An entity
    /// the server deferred shows its acknowledged-baseline state here, which may be older than what
    /// the client applied: read [`ExternalInterpolator::latest`] or
    /// [`ExternalInterpolator::sample`] for what to show.
    pub fn current(&self) -> Option<&WorldSnapshot> {
        self.decoder.current()
    }

    /// Writes `key`'s newest applied state into `out` (cleared first) and returns its tick, or
    /// `None` if the client does not hold `key`.
    pub fn latest(&self, key: K, out: &mut Vec<FieldValue>) -> Option<NetTick> {
        out.clear();
        let (tick, fields) = self.tracks.get(&key.net_id())?.samples.back()?;
        out.extend_from_slice(fields);
        Some(NetTick(*tick))
    }

    /// The newest received tick.
    pub fn newest_tick(&self) -> Option<NetTick> {
        self.newest.map(NetTick)
    }

    /// The playback tick (fractional), once a packet arrived.
    pub fn playback_tick(&self) -> Option<f64> {
        self.playback
    }

    /// The counters.
    pub fn counters(&self) -> InterpolatorCounters {
        self.counters
    }

    /// Advances playback by `ticks` of local time. Never moves it backward.
    pub fn advance(&mut self, ticks: f64) {
        let Some(newest) = self.newest else {
            return;
        };
        let newest = f64::from(newest);
        let target = newest - self.config.delay_ticks;
        let cap = newest + self.config.max_ahead_ticks;
        let step = if ticks.is_finite() { ticks.max(0.0) } else { 0.0 };
        let next = match self.playback {
            None => target,
            Some(p) => {
                let lag = target - p;
                if lag > self.config.snap_ticks {
                    self.counters.snaps += 1;
                    target
                } else {
                    let rate = if lag > 1.0 {
                        1.05
                    } else if lag < -1.0 {
                        0.95
                    } else {
                        1.0
                    };
                    (p + step * rate).min(cap).max(p)
                }
            }
        };
        self.playback = Some(next);
        if !self.leads.is_empty() {
            let dt_ms = step * self.lead_config.ms_per_tick();
            let cfg = self.lead_config;
            let mut exits = 0u64;
            let mut max_w = 0.0_f32;
            self.leads.retain(|_, entry| {
                if entry.weight <= 0.0 && entry.target <= 0.0 {
                    exits += 1;
                    return false;
                }
                entry.prev_weight = entry.weight;
                entry.last_step_ms = dt_ms;
                entry.last_step_distance_m = entry.last_distance_m;
                if entry.target > entry.weight {
                    entry.weight = contact_lead::step_lead_weight_up(entry.weight, entry.target, step, &cfg);
                } else if entry.target < entry.weight {
                    let (next_w, _) = contact_lead::step_lead_weight_down(
                        entry.weight,
                        entry.target,
                        dt_ms,
                        entry.last_distance_m,
                        &cfg,
                    );
                    entry.weight = next_w;
                }
                if entry.weight <= 0.0 && entry.target <= 0.0 && entry.last_distance_m.is_none() {
                    exits += 1;
                    return false;
                }
                if entry.weight > max_w {
                    max_w = entry.weight;
                }
                true
            });
            self.lead_stats.lead_exits += exits;
            self.lead_stats.active_entities = self.leads.len() as u32;
            self.lead_stats.max_active_weight = max_w;
        }
    }

    /// The keys of the entities the client holds, sorted.
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.tracks.keys().filter_map(|id| K::from_net_id(*id))
    }

    /// Writes `key`'s state at the playback tick into `out` (cleared first): floats, vectors and
    /// rotations blend between the two samples around the playback tick, other fields take the
    /// older sample's value. Rotations blend on the short arc and come out unit length
    /// ([`crate::orient::blend_rotation`]); angle fields ([`ExternalInterpolator::set_angle_fields`])
    /// blend the short way around the circle. Before the first sample it shows the first, after the
    /// last it holds the last. Returns `false` (and leaves `out` empty) if the client does not hold
    /// `key`.
    pub fn sample(&self, key: K, out: &mut Vec<FieldValue>) -> bool {
        self.sample_view(key, out).is_some()
    }

    /// [`ExternalInterpolator::sample`], returning the server tick (fractional) the written state
    /// stands for: the playback tick while it blends between two samples, the first sample's tick
    /// before it, and the newest sample's tick while it holds that sample (a lost or deferred
    /// update, or playback at its `max_ahead_ticks` cap). A shot aimed at what the client showed
    /// carries this tick for its target, and the server rewinds the target to it
    /// (`HitHistory::raycast_targets`); the playback tick alone would rewind a held target to where
    /// it truly was, not where it was drawn. `None` (and `out` empty) if the client does not hold
    /// `key`.
    pub fn sample_view(&self, key: K, out: &mut Vec<FieldValue>) -> Option<f64> {
        self.sample_view_by_id(key.net_id(), out)
    }

    fn sample_view_by_id(&self, id: NetId, out: &mut Vec<FieldValue>) -> Option<f64> {
        out.clear();
        let track = self.tracks.get(&id)?;
        let t = self.playback.unwrap_or(f64::MAX);
        let after = track.samples.iter().position(|(tick, _)| f64::from(*tick) > t);
        match after {
            Some(0) => {
                let (tick, f) = track.samples.front()?;
                out.extend_from_slice(f);
                Some(f64::from(*tick))
            }
            None => {
                let (tick, f) = track.samples.back()?;
                out.extend_from_slice(f);
                Some(f64::from(*tick))
            }
            Some(i) => {
                let (Some((ta, a)), Some((tb, b))) = (track.samples.get(i - 1), track.samples.get(i)) else {
                    return None;
                };
                let span = f64::from(tb.wrapping_sub(*ta)).max(1.0);
                let s = ((t - f64::from(*ta)) / span).clamp(0.0, 1.0) as f32;
                out.extend(
                    a.iter()
                        .zip(b)
                        .enumerate()
                        .map(|(i, (x, y))| blend(*x, *y, s, self.angles.get(i).copied().unwrap_or(false))),
                );
                Some(t)
            }
        }
    }

    fn sample_view_tick_only(&self, id: NetId) -> Option<f64> {
        let track = self.tracks.get(&id)?;
        let t = self.playback.unwrap_or(f64::MAX);
        let after = track.samples.iter().position(|(tick, _)| f64::from(*tick) > t);
        match after {
            Some(0) => track.samples.front().map(|(tick, _)| f64::from(*tick)),
            None => track.samples.back().map(|(tick, _)| f64::from(*tick)),
            Some(_) => Some(t),
        }
    }

    /// Samples `key`'s drawn state into `out` (cleared first), blending between its interpolated
    /// snapshot state and `predicted_pose` (sampled at `render_tick`) by `key`'s active
    /// contact-lead weight ([`Self::lead`]), and returns the exact fractional server tick that the
    /// drawn pose stands for (ADR-17379).
    ///
    /// # Unled fast path
    ///
    /// When `key` has no active contact lead (never passed to [`Self::lead`], or finished blending
    /// back to `0.0`), `predicted_pose` is ignored and this writes the exact same fields and
    /// returns the exact same tick as [`Self::sample_view`] (bit-identical).
    ///
    /// # Lag compensation rule
    ///
    /// **Every shot aimed at `key` MUST report the tick returned by this call** (not the shared
    /// [`Self::playback_tick`]) as `key`'s view tick. Specifically:
    ///
    /// - At `weight == 0.0`, the returned tick is [`Self::sample_view`]'s tick.
    /// - At `weight == 1.0`, the returned tick is `render_tick` (the predicted tick at which the
    ///   entity was drawn).
    /// - At `0.0 < weight < 1.0`, the returned tick is
    ///   `interp_tick + (render_tick - interp_tick) * weight`.
    ///
    /// On the server, bound that tick with [`bounded_view_time_with_lead`] before calling
    /// `HitHistory::raycast_targets`.
    ///
    /// Passing an empty `predicted_pose` (`&[]`) while `key` is still blending out reuses the last
    /// predicted pose provided for `key`, so dropping an entity from the local prediction set at
    /// contact exit still blends out smoothly without popping. Returns `None` (leaving `out`
    /// empty) if the client does not hold `key`.
    pub fn sample_with(
        &mut self,
        key: K,
        render_tick: f64,
        predicted_pose: &[FieldValue],
        out: &mut Vec<FieldValue>,
    ) -> Option<f64> {
        let id = key.net_id();
        if !self.leads.contains_key(&id) {
            self.lead_stats.unled_samples += 1;
            return self.sample_view_by_id(id, out);
        }

        let mut scratch = std::mem::take(&mut self.lead_scratch);
        let interp_tick = self.sample_view_by_id(id, &mut scratch);
        let Some(interp_tick) = interp_tick else {
            self.lead_scratch = scratch;
            out.clear();
            return None;
        };

        let cfg = self.lead_config;
        let pos_field = self.position_field;
        let mut prune_now = false;
        let mut drawn_tick = interp_tick;
        let mut used_blend = false;

        if let Some(entry) = self.leads.get_mut(&id) {
            // Pick the live predicted pose when its field count matches the schema; if the caller
            // passed an empty slice while blending out, fall back to the last cached predicted pose.
            let live_matches = predicted_pose.len() == scratch.len();
            if live_matches && (entry.weight > 0.0 || entry.target > 0.0) {
                match &mut entry.last_predicted {
                    Some((t, buf)) => {
                        *t = render_tick;
                        buf.clear();
                        buf.extend_from_slice(predicted_pose);
                    }
                    None => {
                        entry.last_predicted = Some((render_tick, predicted_pose.to_vec()));
                    }
                }
            }
            let pred_source: Option<(f64, &[FieldValue])> = if live_matches {
                Some((render_tick, predicted_pose))
            } else if predicted_pose.is_empty() {
                entry
                    .last_predicted
                    .as_ref()
                    .filter(|(_, buf)| buf.len() == scratch.len())
                    .map(|(t, buf)| (*t, buf.as_slice()))
            } else {
                None
            };

            if let Some((pred_tick, pred_slice)) = pred_source {
                let d_now = contact_lead::field_position_distance(&scratch, pred_slice, pos_field);
                // Retroactive distance guard: if position separation grew since `advance()` stepped
                // weight downward, re-apply the correction speed bound with `d_now` so single-frame
                // blend-out displacement never exceeds the correction cap.
                if entry.weight < entry.prev_weight
                    && entry.last_step_ms > 0.0
                    && let Some(d) = d_now
                    && d > entry.last_step_distance_m.unwrap_or(0.0)
                {
                    let (guarded_w, _) = contact_lead::step_lead_weight_down(
                        entry.prev_weight,
                        entry.target,
                        entry.last_step_ms,
                        Some(d),
                        &cfg,
                    );
                    if guarded_w > entry.weight {
                        entry.weight = guarded_w;
                    }
                }
                if entry.weight < entry.prev_weight
                    && let Some(d) = d_now
                {
                    let actual_step = (entry.prev_weight - entry.weight) * d;
                    if actual_step > self.lead_stats.max_blend_out_step_m {
                        self.lead_stats.max_blend_out_step_m = actual_step;
                    }
                }
                entry.last_distance_m = d_now;
                entry.prev_weight = entry.weight;
                entry.last_step_ms = 0.0;

                let w = entry.weight;
                if w <= 0.0 {
                    out.clear();
                    out.extend_from_slice(&scratch);
                    entry.last_interp_tick = Some(interp_tick);
                    entry.last_predicted_tick = None;
                    entry.last_drawn_tick = Some(interp_tick);
                    if entry.target <= 0.0 {
                        prune_now = true;
                    }
                } else {
                    out.clear();
                    out.extend(scratch.iter().zip(pred_slice).enumerate().map(|(i, (a, b))| {
                        contact_lead::blend_drawn_field(
                            *a,
                            *b,
                            w,
                            self.angles.get(i).copied().unwrap_or(false),
                        )
                    }));
                    drawn_tick = contact_lead::blended_drawn_tick(interp_tick, pred_tick, w);
                    entry.last_interp_tick = Some(interp_tick);
                    entry.last_predicted_tick = pred_tick.is_finite().then_some(pred_tick);
                    entry.last_drawn_tick = Some(drawn_tick);
                    used_blend = true;
                }
            } else {
                out.clear();
                out.extend_from_slice(&scratch);
                entry.last_interp_tick = Some(interp_tick);
                entry.last_drawn_tick = Some(interp_tick);
                if entry.weight <= 0.0 && entry.target <= 0.0 {
                    prune_now = true;
                }
            }
        }

        self.lead_scratch = scratch;
        if prune_now {
            self.leads.remove(&id);
            self.lead_stats.lead_exits += 1;
        }
        self.refresh_lead_gauges();
        if used_blend {
            self.lead_stats.blended_samples += 1;
        } else {
            self.lead_stats.unled_samples += 1;
        }
        Some(drawn_tick)
    }

    /// The exact fractional server tick `key` is drawn at (for lag compensation): returns the
    /// tick last computed by [`Self::sample_with`] while `key` has an active contact lead, and
    /// otherwise the tick [`Self::sample_view`] draws without touching any field buffers.
    pub fn drawn_tick(&self, key: K) -> Option<f64> {
        let id = key.net_id();
        if let Some(entry) = self.leads.get(&id)
            && entry.weight > 0.0
            && let Some(tick) = entry.last_drawn_tick
        {
            return Some(tick);
        }
        self.sample_view_tick_only(id)
    }
}

/// How far a server lets a client's reported view ticks reach before it rewinds a target
/// ([`bounded_view_time`]). Both are in server ticks; a negative or non-finite limit counts as 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTickLimits {
    /// How far behind the server's current tick the shot's playback tick may be: the rewind
    /// window. Size it to the worst round trip plus the client's interpolation delay.
    pub max_rewind_ticks: f64,
    /// How far a target's view tick may sit from the shot's playback tick: a target held on a late
    /// or lost update trails playback by the time since its newest sample, and one shown before its
    /// first sample leads it by up to the interpolation delay.
    pub max_hold_ticks: f64,
}

impl Default for ViewTickLimits {
    /// One second of rewind and a quarter second of hold at 60 Hz.
    fn default() -> Self {
        Self {
            max_rewind_ticks: 60.0,
            max_hold_ticks: 15.0,
        }
    }
}

/// The history time to rewind one target to, from the view tick a client reported for it
/// ([`ExternalInterpolator::sample_view`]) and the playback tick of its shot, bounded on the
/// server.
///
/// Both ticks come from the client, so a modified client could name any tick the history still
/// holds for each target separately and pick, per target, the moment it crossed the shot. This
/// clamps the playback tick into `[now - max_rewind_ticks, now]` and the view tick into
/// `[playback - max_hold_ticks, playback + max_hold_ticks]`, inside the same rewind window. A
/// non-finite playback tick counts as `now`, and a non-finite view tick as the playback tick.
/// The result is never below tick 0 or past `now`.
pub fn bounded_view_time(
    view_tick: f64,
    playback_tick: f64,
    now: u64,
    limits: ViewTickLimits,
) -> regia_detsim::history::HitTime {
    let limit = |x: f64| if x.is_finite() { x.max(0.0) } else { 0.0 };
    let now_f = now as f64;
    let oldest = (now_f - limit(limits.max_rewind_ticks)).max(0.0);
    let playback = if playback_tick.is_finite() {
        playback_tick.clamp(oldest, now_f)
    } else {
        now_f
    };
    let hold = limit(limits.max_hold_ticks);
    let view = if view_tick.is_finite() {
        view_tick
    } else {
        playback
    };
    let view = view.clamp((playback - hold).max(oldest), (playback + hold).min(now_f));
    let whole = view.floor();
    let frac = (view - whole) as f32;
    // `view` is in [0, now], so `whole` converts exactly; a fraction that rounds up to 1.0 in
    // `f32` is the next tick.
    let tick = whole as u64;
    regia_detsim::history::HitTime::new(tick, frac).unwrap_or(regia_detsim::history::HitTime::at(tick + 1))
}

/// One field between two samples at `s` in `0..=1`; `angle` marks an `F32` field holding radians.
fn blend(a: FieldValue, b: FieldValue, s: f32, angle: bool) -> FieldValue {
    match (a, b) {
        (FieldValue::F32(x), FieldValue::F32(y)) if angle => {
            FieldValue::F32(crate::orient::blend_angle(x, y, s))
        }
        (FieldValue::F32(x), FieldValue::F32(y)) => FieldValue::F32(x + (y - x) * s),
        (FieldValue::Vec3(x), FieldValue::Vec3(y)) => FieldValue::Vec3(x.lerp(y, s)),
        (FieldValue::Quat(x), FieldValue::Quat(y)) => {
            FieldValue::Quat(crate::orient::blend_rotation(x, y, s))
        }
        (x, _) => x,
    }
}

#[cfg(test)]
mod tests;
