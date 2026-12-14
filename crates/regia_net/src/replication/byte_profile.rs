// SPDX-License-Identifier: MPL-2.0
//! The bandwidth profiler per entity and component (spec 22 T2.3 tools, spec 72 § 10, ADR-3258).
//!
//! While [`NetByteProfile`] is on, the server's snapshot writer charges every bit it writes for a
//! connection to `(connection, NetId, component, kind)`, where kind is [`ByteKind`]: the first
//! spawn record of a copy, a full state (a spawn record for a copy the client holds, a resend, a
//! component that starts to match), a delta, or a despawn. Bits that belong to no entity (the
//! section's counts, the tick frame's tag, tick and empty message count, the state frames'
//! headers and the padding to whole bytes) are the connection's frame bits. Per tick the entity bits plus the frame bits are
//! exactly eight times the bytes of the replication datagrams the tick produced (the tick frame,
//! when it is sent, and the state frames): `TickBytes::wire_bytes`. Gameplay message bytes in the
//! tick frame are not replication bytes and are not counted (spec 70 counts them).
//!
//! Every relevant entity the send budget left out is a starvation event with its reason (the
//! client rate, the server's total outbound cap, the spawn budget, the one-at-a-time oversize
//! record) and the ticks since it was last sent. A record held back by its profile's
//! `min_interval_ticks` is not starved: that is its rate.
//!
//! Off by default. Off costs one predictable branch per entity record and leaves every packet
//! byte-identical (it only reads what the writer wrote). On, each connection keeps fixed-size
//! rings, allocated when the connection is first profiled: no allocation per tick after that.
//! Queries over a window ([`ConnByteProfile::components`], [`ConnByteProfile::entities`],
//! [`ConnByteProfile::starved`], [`ConnByteProfile::summary`]) allocate their answer.

use std::collections::BTreeMap;

use regia_ecs::prelude::*;

use super::ReplicationRegistry;
use crate::bits::varint_bits;
use crate::model::{NetId, NetTick, PeerId};

/// The component index of an entity record's own bits: its id, spawn kind, parent, ownership
/// bits, the entry count, a state record's framing, and a despawn entry.
pub const COMPONENT_HEADER: u16 = u16::MAX;
/// The component index of the transform block of a record that carries a transform.
pub const COMPONENT_TRANSFORM: u16 = u16::MAX - 1;
/// The default window in ticks (5 s at 60 Hz).
pub const DEFAULT_WINDOW_TICKS: u32 = 300;
/// The largest window in ticks (one minute at 60 Hz).
pub const MAX_WINDOW_TICKS: u32 = 3600;
/// Attribution events each connection keeps by default (16 bytes each: 1 MiB).
pub const DEFAULT_EVENT_CAPACITY: usize = 1 << 16;
/// Starvation events each connection keeps.
pub const STARVE_CAPACITY: usize = 1 << 14;
/// `ticks since the last send` of an entity never sent to the connection.
const NEVER_SENT: u32 = u32::MAX;

/// What a charged bit carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ByteKind {
    /// The first spawn record of a copy.
    Spawn,
    /// Full state: a spawn record for a copy the connection holds (resync, scope regained,
    /// expired baseline), a resend, or a component sent whole in an update.
    Full,
    /// A delta against the connection's baseline (and an update's own header and transform).
    Delta,
    /// A despawn or scope-loss entry.
    Despawn,
}

impl ByteKind {
    /// Every kind, in index order.
    pub const ALL: [ByteKind; 4] = [Self::Spawn, Self::Full, Self::Delta, Self::Despawn];

    /// The lowercase name the agent reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Full => "full",
            Self::Delta => "delta",
            Self::Despawn => "despawn",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Why a relevant entity was not sent this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StarveReason {
    /// The connection's byte budget (`client_rate_bytes` or its `net.set_client_rate` override).
    ClientRate,
    /// The byte budget scaled down by the server's total outbound cap (`server_rate_bytes`).
    ServerRate,
    /// The spawn budget (`spawns_per_send`).
    SpawnBudget,
    /// A record larger than a packet waits while another one is on its way.
    Oversize,
}

impl StarveReason {
    /// Every reason, in index order.
    pub const ALL: [StarveReason; 4] = [
        Self::ClientRate,
        Self::ServerRate,
        Self::SpawnBudget,
        Self::Oversize,
    ];

    /// The lowercase name the agent reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClientRate => "client_rate",
            Self::ServerRate => "server_rate",
            Self::SpawnBudget => "spawn_budget",
            Self::Oversize => "oversize",
        }
    }

    fn from_index(i: u8) -> Self {
        Self::ALL.get(usize::from(i)).copied().unwrap_or(Self::ClientRate)
    }
}

/// The name of a component index in a profile row: the registered type name, or `$header` /
/// `$transform` for the record's own bits.
pub fn component_name(registry: &ReplicationRegistry, component: u16) -> &'static str {
    match component {
        COMPONENT_HEADER => "$header",
        COMPONENT_TRANSFORM => "$transform",
        ci => registry.get(ci).map_or("?", |c| c.name),
    }
}

/// One entry of an encoded record: a component, its encoded payload and the bits the entry takes
/// on the wire (index, entry kind, length and payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompCost {
    /// The registered component index.
    pub(crate) ci: u16,
    /// Bytes the budget counters charge (`ConnBandwidth`): unchanged by the profiler.
    pub(crate) bytes: usize,
    /// Bits of the whole entry.
    pub(crate) bits: u32,
    /// Sent whole (else a delta or a removal).
    pub(crate) full: bool,
}

impl CompCost {
    /// The entry of component `ci` with `payload_bits` of payload.
    pub(crate) fn entry(ci: u16, payload_bits: usize, bytes: usize, full: bool) -> Self {
        let bits = varint_bits(u64::from(ci)) + 2 + varint_bits(payload_bits as u64) + payload_bits;
        Self {
            ci,
            bytes,
            bits: bits as u32,
            full,
        }
    }
}

/// The bits of an encoded record outside its component entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RecordCost {
    /// The record's own bits ([`COMPONENT_HEADER`]).
    pub(crate) header: u32,
    /// The transform block ([`COMPONENT_TRANSFORM`]), 0 when no transform travels.
    pub(crate) transform: u32,
}

impl RecordCost {
    /// Splits a record of `total` bits: `transform` bits of transform block (charged to the
    /// header when `transform_sent` is false), the entries, and the rest is header.
    pub(crate) fn split(total: usize, transform: usize, transform_sent: bool, entries: &[CompCost]) -> Self {
        let comps: usize = entries.iter().map(|c| c.bits as usize).sum();
        let transform = if transform_sent { transform } else { 0 };
        Self {
            header: total.saturating_sub(comps + transform) as u32,
            transform: transform as u32,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ByteEvent {
    tick: u32,
    net_id: u32,
    bits: u32,
    component: u16,
    kind: u8,
}

#[derive(Debug, Clone, Copy, Default)]
struct StarveEvent {
    tick: u32,
    net_id: u32,
    since: u32,
    reason: u8,
}

/// One tick of one connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickBytes {
    /// The send tick.
    pub tick: NetTick,
    /// Bytes of the replication datagrams of the tick: the tick frame (when sent) and the state
    /// frames.
    pub wire_bytes: u32,
    /// Bits charged to entities.
    pub entity_bits: u32,
    /// Bits charged to no entity: counts, frame headers, padding (`entity_bits + frame_bits ==
    /// 8 × wire_bytes`).
    pub frame_bits: u32,
    /// Relevant entities the budget left out.
    pub starved: u32,
}

/// A ring of fixed capacity: allocated once, then overwritten oldest first.
#[derive(Debug, Clone, Default)]
struct Ring<T> {
    buf: Vec<T>,
    cap: usize,
    /// Where the next write goes once full.
    next: usize,
}

impl<T: Copy> Ring<T> {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            cap,
            next: 0,
        }
    }

    /// Adds `v`; returns the value it overwrote.
    fn push(&mut self, v: T) -> Option<T> {
        if self.cap == 0 {
            return Some(v);
        }
        if self.buf.len() < self.cap {
            self.buf.push(v);
            return None;
        }
        let at = self.next;
        self.next = (self.next + 1) % self.cap;
        self.buf.get_mut(at).map(|slot| std::mem::replace(slot, v))
    }

    /// Oldest first.
    fn iter(&self) -> impl Iterator<Item = &T> {
        let (head, tail) = self.buf.split_at(self.next.min(self.buf.len()));
        tail.iter().chain(head.iter())
    }

    fn newest(&self) -> Option<&T> {
        if self.buf.len() < self.cap || self.next == 0 {
            self.buf.last()
        } else {
            self.buf.get(self.next - 1)
        }
    }
}

/// What a window of a connection holds: totals and the full-versus-delta split.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowSummary {
    /// The first tick of the window.
    pub from_tick: NetTick,
    /// The newest profiled tick.
    pub to_tick: NetTick,
    /// Send ticks profiled inside the window.
    pub send_ticks: u32,
    /// Replication datagram bytes.
    pub wire_bytes: u64,
    /// Bits charged to entities.
    pub entity_bits: u64,
    /// Bits charged to no entity.
    pub frame_bits: u64,
    /// Entity bits by [`ByteKind`] (index order).
    pub bits_by_kind: [u64; 4],
    /// Starvation events (entity × tick).
    pub starved: u64,
    /// Attribution events of the window were overwritten (the ring is too small for the
    /// window): per-entity and per-component rows cover only the newest part of it. Totals,
    /// kinds and the wire bytes come from per-tick rows and stay exact.
    pub truncated: bool,
}

impl WindowSummary {
    /// Spawn plus full bits over spawn, full and delta bits (0 with neither).
    pub fn full_ratio(&self) -> f64 {
        let full = self.bits_by_kind[0] + self.bits_by_kind[1];
        let all = full + self.bits_by_kind[2];
        if all == 0 { 0.0 } else { full as f64 / all as f64 }
    }
}

/// One component in a window (or one component of one entity).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentBits {
    /// The registered component index, or [`COMPONENT_HEADER`] / [`COMPONENT_TRANSFORM`].
    pub component: u16,
    /// Bits by [`ByteKind`] (index order).
    pub bits_by_kind: [u64; 4],
}

impl ComponentBits {
    /// Every bit of the row.
    pub fn bits(&self) -> u64 {
        self.bits_by_kind.iter().sum()
    }
}

/// One entity in a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityBits {
    /// The entity.
    pub net_id: NetId,
    /// Bits by [`ByteKind`] (index order).
    pub bits_by_kind: [u64; 4],
    /// Its components, largest first.
    pub components: Vec<ComponentBits>,
    /// Ticks of the window the budget left it out.
    pub starved_ticks: u32,
}

impl EntityBits {
    /// Every bit of the entity.
    pub fn bits(&self) -> u64 {
        self.bits_by_kind.iter().sum()
    }
}

/// A relevant entity the budget left out in a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StarvedEntity {
    /// The entity.
    pub net_id: NetId,
    /// Ticks of the window it was left out.
    pub starved_ticks: u32,
    /// The reason at its newest starved tick.
    pub reason: StarveReason,
    /// Its newest starved tick.
    pub last_starved: NetTick,
    /// Ticks between its last send and its newest starved tick (`None`: never sent).
    pub ticks_since_sent: Option<u32>,
}

/// The profile of one connection.
#[derive(Debug, Clone, Default)]
pub struct ConnByteProfile {
    events: Ring<ByteEvent>,
    starves: Ring<StarveEvent>,
    ticks: Ring<TickBytes>,
    /// The newest tick of an overwritten attribution event.
    evicted_tick: Option<u32>,
    /// The newest tick of an overwritten starvation event.
    starve_evicted_tick: Option<u32>,
    /// The tick being written.
    tick: u32,
    section_bits: u64,
    state_bits: u64,
    starved_now: u32,
    /// Ticks profiled since the connection was first profiled.
    pub ticks_profiled: u64,
    /// Every replication datagram byte since the connection was first profiled.
    pub wire_bytes_total: u64,
}

impl ConnByteProfile {
    fn new(window_ticks: u32, event_capacity: usize) -> Self {
        Self {
            events: Ring::new(event_capacity),
            starves: Ring::new(STARVE_CAPACITY),
            ticks: Ring::new(window_ticks as usize),
            ..Self::default()
        }
    }

    pub(crate) fn begin_tick(&mut self, tick: NetTick) {
        self.tick = tick.0;
        self.section_bits = 0;
        self.state_bits = 0;
        self.starved_now = 0;
    }

    /// Charges `bits` to an entity's component. `in_section`: the bits are in the tick frame's
    /// replication section (else in a state frame).
    pub(crate) fn charge(
        &mut self,
        id: NetId,
        component: u16,
        kind: ByteKind,
        bits: usize,
        in_section: bool,
    ) {
        if bits == 0 {
            return;
        }
        if in_section {
            self.section_bits += bits as u64;
        } else {
            self.state_bits += bits as u64;
        }
        let ev = ByteEvent {
            tick: self.tick,
            net_id: id.0,
            bits: bits as u32,
            component,
            kind: kind.index() as u8,
        };
        if let Some(old) = self.events.push(ev) {
            self.evicted_tick = Some(self.evicted_tick.map_or(old.tick, |t| t.max(old.tick)));
        }
    }

    /// Charges an encoded record: its header and transform to `kind`, each entry to its
    /// component (`entry_kind` decides an entry's kind from whether it is sent whole).
    pub(crate) fn charge_record(
        &mut self,
        id: NetId,
        kind: ByteKind,
        cost: RecordCost,
        entries: &[CompCost],
        entry_kind: fn(ByteKind, bool) -> ByteKind,
        in_section: bool,
    ) {
        self.charge(id, COMPONENT_HEADER, kind, cost.header as usize, in_section);
        self.charge(id, COMPONENT_TRANSFORM, kind, cost.transform as usize, in_section);
        for c in entries {
            self.charge(id, c.ci, entry_kind(kind, c.full), c.bits as usize, in_section);
        }
    }

    /// A relevant entity the budget left out this tick; `last_sent` is its last send.
    pub(crate) fn starve(&mut self, id: NetId, reason: StarveReason, last_sent: Option<NetTick>) {
        self.starved_now += 1;
        let ev = StarveEvent {
            tick: self.tick,
            net_id: id.0,
            since: last_sent.map_or(NEVER_SENT, |t| self.tick.saturating_sub(t.0)),
            reason: reason as u8,
        };
        if let Some(old) = self.starves.push(ev) {
            self.starve_evicted_tick = Some(self.starve_evicted_tick.map_or(old.tick, |t| t.max(old.tick)));
        }
    }

    /// Closes the tick: `section_bits` is the replication section's length, `frame_sent` whether
    /// the tick frame goes out, `state_bytes` the state frames' bytes.
    pub(crate) fn end_tick(&mut self, section_bits: usize, frame_sent: bool, state_bytes: usize) {
        let _span = tracing::trace_span!("net_byte_profile").entered();
        // The tick frame: its tag (8 bits), the tick, the section and an empty reliable-message
        // list (its count, `runtime::write_messages`), padded to whole bytes.
        let frame_bytes = if frame_sent {
            (8 + varint_bits(u64::from(self.tick)) + section_bits + varint_bits(0)).div_ceil(8)
        } else {
            0
        };
        let wire_bytes = (frame_bytes + state_bytes) as u64;
        let entity_bits = self.section_bits + self.state_bits;
        let row = TickBytes {
            tick: NetTick(self.tick),
            wire_bytes: wire_bytes as u32,
            entity_bits: entity_bits as u32,
            frame_bits: (wire_bytes * 8).saturating_sub(entity_bits) as u32,
            starved: self.starved_now,
        };
        self.ticks.push(row);
        self.ticks_profiled += 1;
        self.wire_bytes_total += wire_bytes;
    }

    /// The per-tick rows, oldest first (as many as the window holds).
    pub fn tick_rows(&self) -> impl Iterator<Item = &TickBytes> {
        self.ticks.iter()
    }

    /// The newest profiled tick.
    pub fn last_tick(&self) -> Option<NetTick> {
        self.ticks.newest().map(|t| t.tick)
    }

    /// The first tick of a window of `window_ticks` ending at the newest profiled tick.
    fn window_start(&self, window_ticks: u32) -> u32 {
        let last = self.last_tick().map_or(0, |t| t.0);
        last.saturating_sub(window_ticks.max(1) - 1)
    }

    fn window_events(&self, window_ticks: u32) -> impl Iterator<Item = &ByteEvent> {
        let from = self.window_start(window_ticks);
        self.events.iter().filter(move |e| e.tick >= from)
    }

    /// Totals of the last `window_ticks` ticks.
    pub fn summary(&self, window_ticks: u32) -> WindowSummary {
        let from = self.window_start(window_ticks);
        let mut s = WindowSummary {
            from_tick: NetTick(from),
            to_tick: self.last_tick().unwrap_or_default(),
            truncated: self.evicted_tick.is_some_and(|t| t >= from),
            ..WindowSummary::default()
        };
        for t in self.ticks.iter().filter(|t| t.tick.0 >= from) {
            s.send_ticks += 1;
            s.wire_bytes += u64::from(t.wire_bytes);
            s.entity_bits += u64::from(t.entity_bits);
            s.frame_bits += u64::from(t.frame_bits);
            s.starved += u64::from(t.starved);
        }
        for e in self.window_events(window_ticks) {
            if let Some(b) = s.bits_by_kind.get_mut(usize::from(e.kind)) {
                *b += u64::from(e.bits);
            }
        }
        s
    }

    /// Bits per component over the last `window_ticks` ticks, largest first (ties by index).
    pub fn components(&self, window_ticks: u32) -> Vec<ComponentBits> {
        let mut map: BTreeMap<u16, [u64; 4]> = BTreeMap::new();
        for e in self.window_events(window_ticks) {
            let row = map.entry(e.component).or_default();
            if let Some(b) = row.get_mut(usize::from(e.kind)) {
                *b += u64::from(e.bits);
            }
        }
        sorted_components(map)
    }

    /// The `top` entities by bits over the last `window_ticks` ticks, largest first (ties by
    /// id), each with its components.
    pub fn entities(&self, window_ticks: u32, top: usize) -> Vec<EntityBits> {
        let mut map: BTreeMap<u32, BTreeMap<u16, [u64; 4]>> = BTreeMap::new();
        for e in self.window_events(window_ticks) {
            let row = map.entry(e.net_id).or_default().entry(e.component).or_default();
            if let Some(b) = row.get_mut(usize::from(e.kind)) {
                *b += u64::from(e.bits);
            }
        }
        let starved = self.starved_counts(window_ticks);
        let mut rows: Vec<EntityBits> = map
            .into_iter()
            .map(|(id, comps)| {
                let components = sorted_components(comps);
                let mut bits_by_kind = [0u64; 4];
                for c in &components {
                    for (sum, b) in bits_by_kind.iter_mut().zip(c.bits_by_kind) {
                        *sum += b;
                    }
                }
                EntityBits {
                    net_id: NetId(id),
                    bits_by_kind,
                    components,
                    starved_ticks: starved.get(&id).map_or(0, |s| s.starved_ticks),
                }
            })
            .collect();
        rows.sort_by(|a, b| b.bits().cmp(&a.bits()).then_with(|| a.net_id.cmp(&b.net_id)));
        rows.truncate(top);
        rows
    }

    fn starved_counts(&self, window_ticks: u32) -> BTreeMap<u32, StarvedEntity> {
        let from = self.window_start(window_ticks);
        let mut map: BTreeMap<u32, StarvedEntity> = BTreeMap::new();
        for s in self.starves.iter().filter(|s| s.tick >= from) {
            let row = map.entry(s.net_id).or_insert(StarvedEntity {
                net_id: NetId(s.net_id),
                starved_ticks: 0,
                reason: StarveReason::from_index(s.reason),
                last_starved: NetTick(s.tick),
                ticks_since_sent: None,
            });
            row.starved_ticks += 1;
            // Oldest first: the last write is the newest event.
            row.reason = StarveReason::from_index(s.reason);
            row.last_starved = NetTick(s.tick);
            row.ticks_since_sent = (s.since != NEVER_SENT).then_some(s.since);
        }
        map
    }

    /// Relevant entities the budget left out over the last `window_ticks` ticks, most starved
    /// first (ties by id).
    pub fn starved(&self, window_ticks: u32) -> Vec<StarvedEntity> {
        let mut rows: Vec<StarvedEntity> = self.starved_counts(window_ticks).into_values().collect();
        rows.sort_by(|a, b| {
            b.starved_ticks
                .cmp(&a.starved_ticks)
                .then_with(|| a.net_id.cmp(&b.net_id))
        });
        rows
    }

    /// Starvation events of the window were overwritten (counts cover only the newest part).
    pub fn starved_truncated(&self, window_ticks: u32) -> bool {
        let from = self.window_start(window_ticks);
        self.starve_evicted_tick.is_some_and(|t| t >= from)
    }

    /// Every bit charged to `component` over the last `window_ticks` ticks.
    pub fn component_bits(&self, window_ticks: u32, component: u16) -> u64 {
        self.window_events(window_ticks)
            .filter(|e| e.component == component)
            .map(|e| u64::from(e.bits))
            .sum()
    }
}

fn sorted_components(map: BTreeMap<u16, [u64; 4]>) -> Vec<ComponentBits> {
    let mut rows: Vec<ComponentBits> = map
        .into_iter()
        .map(|(component, bits_by_kind)| ComponentBits {
            component,
            bits_by_kind,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.bits()
            .cmp(&a.bits())
            .then_with(|| a.component.cmp(&b.component))
    });
    rows
}

/// The profiler's switch, window and per-connection profiles (server worlds). Absent or off:
/// nothing is profiled.
#[derive(Resource, Debug, Clone)]
pub struct NetByteProfile {
    enabled: bool,
    window_ticks: u32,
    event_capacity: usize,
    conns: BTreeMap<PeerId, ConnByteProfile>,
}

impl Default for NetByteProfile {
    fn default() -> Self {
        Self {
            enabled: false,
            window_ticks: DEFAULT_WINDOW_TICKS,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            conns: BTreeMap::new(),
        }
    }
}

impl NetByteProfile {
    /// A profile that is on, with a window of `window_ticks` (clamped to
    /// `1..=MAX_WINDOW_TICKS`) and `event_capacity` attribution events per connection.
    pub fn on(window_ticks: u32, event_capacity: usize) -> Self {
        Self {
            enabled: true,
            window_ticks: window_ticks.clamp(1, MAX_WINDOW_TICKS),
            event_capacity: event_capacity.max(1),
            conns: BTreeMap::new(),
        }
    }

    /// Whether the writer charges bits now.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Turns charging on or off; what was profiled stays readable.
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
    }

    /// The window in ticks: the most a query covers.
    pub fn window_ticks(&self) -> u32 {
        self.window_ticks
    }

    /// Attribution events each connection keeps.
    pub fn event_capacity(&self) -> usize {
        self.event_capacity
    }

    /// A new window (clamped to `1..=MAX_WINDOW_TICKS`); the profiled data is dropped when it
    /// changes, since the rings are sized by it.
    pub fn set_window_ticks(&mut self, window_ticks: u32) {
        let w = window_ticks.clamp(1, MAX_WINDOW_TICKS);
        if w != self.window_ticks {
            self.window_ticks = w;
            self.conns.clear();
        }
    }

    /// Drops every connection's data.
    pub fn clear(&mut self) {
        self.conns.clear();
    }

    /// The profiled connections.
    pub fn peers(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.conns.keys().copied()
    }

    /// One connection's profile.
    pub fn conn(&self, peer: PeerId) -> Option<&ConnByteProfile> {
        self.conns.get(&peer)
    }

    /// Takes a connection's profile for one gather (a new one on its first).
    pub(crate) fn take_conn(&mut self, peer: PeerId) -> ConnByteProfile {
        match self.conns.get_mut(&peer) {
            Some(c) => std::mem::take(c),
            None => ConnByteProfile::new(self.window_ticks, self.event_capacity),
        }
    }

    /// Gives a connection's profile back after a gather.
    pub(crate) fn put_conn(&mut self, peer: PeerId, profile: ConnByteProfile) {
        match self.conns.get_mut(&peer) {
            Some(c) => *c = profile,
            None => {
                self.conns.insert(peer, profile);
            }
        }
    }

    /// Forgets connections that are gone.
    pub(crate) fn retain(&mut self, keep: impl Fn(PeerId) -> bool) {
        self.conns.retain(|p, _| keep(*p));
    }
}

/// Turns the profiler on (with the default window, or keeping the current one) or off on a
/// server world.
pub fn set_byte_profile(world: &mut World, on: bool) {
    match world.get_resource_mut::<NetByteProfile>() {
        Some(mut p) => p.set_enabled(on),
        None if on => world.insert_resource(NetByteProfile::on(DEFAULT_WINDOW_TICKS, DEFAULT_EVENT_CAPACITY)),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_overwrites_oldest_first_and_never_grows() {
        let mut r: Ring<u32> = Ring::new(3);
        let cap = r.buf.capacity();
        assert_eq!(r.push(1), None);
        assert_eq!(r.push(2), None);
        assert_eq!(r.push(3), None);
        assert_eq!(r.push(4), Some(1));
        assert_eq!(r.push(5), Some(2));
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(r.newest(), Some(&5));
        assert_eq!(r.buf.capacity(), cap);
        let mut empty: Ring<u32> = Ring::new(0);
        assert_eq!(empty.push(9), Some(9));
        assert_eq!(empty.newest(), None);
    }

    #[test]
    fn a_tick_balances_entity_and_frame_bits_to_whole_bytes() {
        let mut p = ConnByteProfile::new(10, 64);
        p.begin_tick(NetTick(5));
        p.charge(NetId(1), 0, ByteKind::Spawn, 40, true);
        p.charge(NetId(1), COMPONENT_HEADER, ByteKind::Spawn, 7, true);
        p.charge(NetId(2), 3, ByteKind::Delta, 24, false);
        // Section 47 entity bits + 5 count bits; state frame 6 bytes.
        p.end_tick(52, true, 6);
        let row = *p.tick_rows().next().expect("one row");
        // 8 tag + 8 tick (one varint group) + 52 section + 8 empty message count = 76 bits = 10
        // bytes, plus 6 state bytes.
        assert_eq!(row.wire_bytes, 16);
        assert_eq!(row.entity_bits, 71);
        assert_eq!(
            u64::from(row.entity_bits + row.frame_bits),
            8 * u64::from(row.wire_bytes)
        );
        let s = p.summary(10);
        assert_eq!(s.bits_by_kind, [47, 0, 24, 0]);
        assert!((s.full_ratio() - 47.0 / 71.0).abs() < 1e-12);
        let ents = p.entities(10, 1);
        assert_eq!(ents.len(), 1);
        assert_eq!(ents[0].net_id, NetId(1));
        assert_eq!(ents[0].components[0].component, 0);
        let comps = p.components(10);
        assert_eq!(comps[0].bits(), 40);
        assert_eq!(comps[2].bits(), 7);
    }

    #[test]
    fn a_quiet_state_channel_tick_has_no_frame() {
        let mut p = ConnByteProfile::new(4, 8);
        p.begin_tick(NetTick(9));
        p.end_tick(5, false, 0);
        assert_eq!(p.tick_rows().next().map(|r| r.wire_bytes), Some(0));
    }

    #[test]
    fn windows_cut_by_tick_and_report_overwritten_events() {
        let mut p = ConnByteProfile::new(100, 4);
        for t in 1..=6u32 {
            p.begin_tick(NetTick(t));
            p.charge(NetId(t), 0, ByteKind::Delta, 8, true);
            p.starve(NetId(42), StarveReason::ClientRate, Some(NetTick(1)));
            p.end_tick(16, true, 0);
        }
        let s = p.summary(3);
        assert_eq!(s.from_tick, NetTick(4));
        assert_eq!(s.send_ticks, 3);
        assert_eq!(s.bits_by_kind[2], 24);
        assert!(
            !s.truncated,
            "ticks 3 and older were overwritten, outside the window"
        );
        assert!(p.summary(5).truncated);
        let starved = p.starved(3);
        assert_eq!(starved.len(), 1);
        assert_eq!(starved[0].starved_ticks, 3);
        assert_eq!(starved[0].ticks_since_sent, Some(5));
        assert_eq!(starved[0].last_starved, NetTick(6));
        assert_eq!(p.entities(3, 10).len(), 3);
    }

    #[test]
    fn names_and_switch() {
        let reg = ReplicationRegistry::default();
        assert_eq!(component_name(&reg, COMPONENT_HEADER), "$header");
        assert_eq!(component_name(&reg, COMPONENT_TRANSFORM), "$transform");
        assert_eq!(component_name(&reg, 0), "?");
        let mut world = World::new();
        set_byte_profile(&mut world, false);
        assert!(world.get_resource::<NetByteProfile>().is_none());
        set_byte_profile(&mut world, true);
        assert!(world.resource::<NetByteProfile>().is_enabled());
        set_byte_profile(&mut world, false);
        assert!(!world.resource::<NetByteProfile>().is_enabled());
        let mut p = NetByteProfile::on(0, 0);
        assert_eq!(p.window_ticks(), 1);
        p.set_window_ticks(10_000);
        assert_eq!(p.window_ticks(), MAX_WINDOW_TICKS);
        assert_eq!(
            ByteKind::ALL.map(ByteKind::as_str),
            ["spawn", "full", "delta", "despawn"]
        );
        assert_eq!(
            StarveReason::ALL.map(StarveReason::as_str),
            ["client_rate", "server_rate", "spawn_budget", "oversize"]
        );
    }
}
