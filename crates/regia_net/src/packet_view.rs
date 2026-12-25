// SPDX-License-Identifier: MPL-2.0
//! The packet journal: a bounded record of the frames a net node sent and received, each opened
//! into a tree of its fields with exact bit sizes (spec 70 § 8.1 frames, spec 72 § 4 state
//! records).
//!
//! [`PacketJournalPlugin`] taps the node's inbox after the transport fills it and its outbox
//! before the transport sends it, so every frame of the runtime is seen once, whole, before the
//! bridge splits it into parts. A frame's tree is built by [`describe_frame`]: the children of a
//! node always cover the node's bits exactly, so a field the reader cannot decode is one
//! `undecoded` leaf rather than a gap. Messages with a target entity and state records name their
//! entity, which gives the per-entity call counts and bandwidth of [`EntityTraffic`].
//!
//! The journal costs nothing while [`PacketJournal::enabled`] is false. Enabled, it keeps the
//! newest [`JOURNAL_CAPACITY`] frames; each tree holds at most [`MAX_TREE_NODES`] nodes, and the
//! rest of a frame past that is one leaf.

use std::collections::{BTreeMap, VecDeque};

use regia_app::{App, Plugin, PostUpdate, PreUpdate};
use regia_ecs::prelude::*;
use serde::Serialize;

use crate::bits::{BitReader, DecodeError};
use crate::message::Channel;
use crate::plugin::NetSet;
use crate::runtime::{Datagram, NetNode};

/// Frames the journal keeps; the oldest goes first.
pub const JOURNAL_CAPACITY: usize = 256;
/// Nodes one frame's tree holds at most; past it, the rest of the frame is one leaf.
pub const MAX_TREE_NODES: usize = 1024;

const TAG_TICK: u8 = 1;
const TAG_UMSG: u8 = 2;
const TAG_CMSG: u8 = 3;
const TAG_ACK: u8 = 4;
const TAG_INPUT: u8 = 5;
const TAG_INPUT_ACK: u8 = 6;
const TAG_STATE: u8 = 7;
const TAG_STATE_ENTROPY: u8 = crate::entropy::TAG_STATE_ENTROPY;
const TAG_RUMSG: u8 = 9;
const TAG_PAUSE: u8 = crate::pause_wire::TAG_PAUSE;
const TAG_TICK_RUNS: u8 = crate::runtime::TAG_TICK_RUNS;

/// What one node of a frame's tree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PacketField {
    /// The whole frame (the root).
    Frame,
    /// The frame tag (8 bits).
    Tag,
    /// The sender's tick.
    Tick,
    /// A sequence number (a state frame's, or an unreliable message's).
    Seq,
    /// A count prefix.
    Count,
    /// One message of a message list.
    Message,
    /// A message's registered type index.
    MessageType,
    /// The bit telling whether a target entity follows.
    HasTarget,
    /// A message's target entity.
    Target,
    /// A length prefix.
    Length,
    /// A message's payload bytes.
    Payload,
    /// The replication section of a tick frame (ownership, spawns, updates, despawns).
    Section,
    /// One state record (one entity).
    Record,
    /// A state record's entity id.
    RecordId,
    /// A state record's body length prefix.
    RecordBits,
    /// A state record's kind (spawn, repeat spawn, update, far update).
    RecordKind,
    /// The rest of a body this view does not open.
    Body,
    /// An entropy-coded state frame's flags byte.
    Flags,
    /// An entropy-coded state frame's coded bytes.
    Coded,
    /// The decoded records of a coded state frame: sizes before the range coder, outside the
    /// frame's bit sum.
    Decoded,
    /// The entities a client asks the server to resend whole.
    Resync,
    /// One resync entity id.
    ResyncId,
    /// Bits the reader could not decode, or past [`MAX_TREE_NODES`].
    Undecoded,
    /// The zero bits that pad the frame to whole bytes.
    Padding,
}

impl PacketField {
    /// The field's stable snake_case name, as the agent surface writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Tag => "tag",
            Self::Tick => "tick",
            Self::Seq => "seq",
            Self::Count => "count",
            Self::Message => "message",
            Self::MessageType => "message_type",
            Self::HasTarget => "has_target",
            Self::Target => "target",
            Self::Length => "length",
            Self::Payload => "payload",
            Self::Section => "section",
            Self::Record => "record",
            Self::RecordId => "record_id",
            Self::RecordBits => "record_bits",
            Self::RecordKind => "record_kind",
            Self::Body => "body",
            Self::Flags => "flags",
            Self::Coded => "coded",
            Self::Decoded => "decoded",
            Self::Resync => "resync",
            Self::ResyncId => "resync_id",
            Self::Undecoded => "undecoded",
            Self::Padding => "padding",
        }
    }
}

/// One node of a frame's tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PacketNode {
    /// What the node is.
    pub field: PacketField,
    /// Its size in bits. A node's children cover exactly these bits, except a
    /// [`PacketField::Decoded`] child, which counts the bits before the range coder.
    pub bits: usize,
    /// The decoded value of a scalar field (tag, tick, count, id, length, type, kind).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<u64>,
    /// The entity (net id) this node is about: a message's target, a record's entity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<u32>,
    /// The node's parts, in wire order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<PacketNode>,
}

impl PacketNode {
    fn leaf(field: PacketField, bits: usize, value: Option<u64>) -> Self {
        Self {
            field,
            bits,
            value,
            entity: None,
            children: Vec::new(),
        }
    }

    /// The node and every node below it, depth first.
    #[must_use]
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Self::count).sum::<usize>()
    }

    /// Whether the children's bits add up to this node's bits, at every level (a
    /// [`PacketField::Decoded`] subtree is outside its parent's sum).
    #[must_use]
    pub fn sums_hold(&self) -> bool {
        let covered: usize = self
            .children
            .iter()
            .filter(|c| c.field != PacketField::Decoded)
            .map(|c| c.bits)
            .sum();
        (self.children.is_empty() || covered == self.bits) && self.children.iter().all(Self::sums_hold)
    }
}

/// The kind name of a frame tag, as the journal and the agent surface write it.
#[must_use]
pub const fn frame_kind(tag: u8) -> &'static str {
    match tag {
        TAG_TICK => "tick",
        TAG_UMSG => "unreliable_messages",
        TAG_CMSG => "client_messages",
        TAG_ACK => "ack",
        TAG_INPUT => "input",
        TAG_INPUT_ACK => "input_ack",
        TAG_STATE => "state",
        TAG_STATE_ENTROPY => "state_entropy",
        TAG_RUMSG => "unordered_messages",
        TAG_PAUSE => "pause",
        TAG_TICK_RUNS => "tick_runs",
        _ => "unknown",
    }
}

/// The state record kind names, by the record's 2-bit kind.
pub const RECORD_KINDS: [&str; 4] = ["spawn", "repeat_spawn", "update", "far_update"];

/// One entity's share of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct EntityCost {
    /// The entity's net id.
    pub entity: u32,
    /// Messages targeted at it.
    pub calls: u32,
    /// State records about it.
    pub records: u32,
    /// Bits of those messages and records.
    pub bits: u64,
}

/// One entity's traffic summed over frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct EntityTraffic {
    /// Messages targeted at it.
    pub calls: u64,
    /// State records about it.
    pub records: u64,
    /// Bits of those messages and records.
    pub bits: u64,
    /// Frames that carried any of them.
    pub packets: u64,
}

impl EntityTraffic {
    /// Adds one frame's share.
    pub fn add(&mut self, cost: &EntityCost) {
        self.calls += u64::from(cost.calls);
        self.records += u64::from(cost.records);
        self.bits += cost.bits;
        self.packets += 1;
    }
}

/// Which way a frame went, seen from the journaling node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PacketDirection {
    /// The node sent it.
    Sent,
    /// The node received it.
    Received,
}

impl PacketDirection {
    /// `sent` or `received`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Received => "received",
        }
    }
}

/// One journaled frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalPacket {
    /// The journal's sequence number, from 1, never reused.
    pub seq: u64,
    /// The node's frame (the journal counts the frames it tapped).
    pub frame: u64,
    /// The connection: on a server, the client peer; on a client, the server (0).
    pub peer: u32,
    /// Sent or received.
    pub direction: PacketDirection,
    /// The delivery class ([`Channel::as_str`]).
    pub channel: &'static str,
    /// The frame kind ([`frame_kind`]).
    pub kind: &'static str,
    /// The frame's size in bits (whole bytes, before the transport's own headers).
    pub bits: usize,
    /// The frame opened into its fields.
    pub root: PacketNode,
    /// The entities the frame carries, by net id, with their shares.
    pub entities: Vec<EntityCost>,
}

impl JournalPacket {
    /// Whether the frame passes `filter`.
    #[must_use]
    pub fn matches(&self, filter: &PacketFilter) -> bool {
        filter.peer.is_none_or(|p| p == self.peer)
            && filter.direction.is_none_or(|d| d == self.direction)
            && filter
                .entity
                .is_none_or(|e| self.entities.iter().any(|c| c.entity == e))
    }
}

/// A selection of journaled frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketFilter {
    /// Only this connection's frames.
    pub peer: Option<u32>,
    /// Only frames carrying this entity.
    pub entity: Option<u32>,
    /// Only frames going this way.
    pub direction: Option<PacketDirection>,
}

/// The node's packet journal. A resource; [`PacketJournalPlugin`] fills it.
#[derive(Resource, Debug, Clone, Default)]
pub struct PacketJournal {
    /// Whether the taps record frames. Off, they return at once.
    pub enabled: bool,
    next_seq: u64,
    frames: u64,
    packets: VecDeque<JournalPacket>,
}

impl PacketJournal {
    /// An enabled, empty journal.
    #[must_use]
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// The frames kept, oldest first.
    pub fn packets(&self) -> impl Iterator<Item = &JournalPacket> {
        self.packets.iter()
    }

    /// The kept frames with a sequence number above `seq`, oldest first.
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &JournalPacket> {
        let skip = self.packets.partition_point(|p| p.seq <= seq);
        self.packets.iter().skip(skip)
    }

    /// The frame numbered `seq`, if still kept.
    #[must_use]
    pub fn get(&self, seq: u64) -> Option<&JournalPacket> {
        let i = self.packets.binary_search_by_key(&seq, |p| p.seq).ok()?;
        self.packets.get(i)
    }

    /// The newest sequence number handed out (0 before the first frame).
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.next_seq
    }

    /// Records one frame.
    pub fn record(&mut self, peer: u32, direction: PacketDirection, channel: Channel, bytes: &[u8]) {
        self.next_seq += 1;
        let (root, entities) = describe_frame(bytes);
        let packet = JournalPacket {
            seq: self.next_seq,
            frame: self.frames,
            peer,
            direction,
            channel: channel.as_str(),
            kind: frame_kind(bytes.first().copied().unwrap_or(0)),
            bits: bytes.len() * 8,
            root,
            entities,
        };
        if self.packets.len() == JOURNAL_CAPACITY {
            self.packets.pop_front();
        }
        self.packets.push_back(packet);
    }

    /// Drops every kept frame; the sequence keeps counting.
    pub fn clear(&mut self) {
        self.packets.clear();
    }
}

/// Per-entity traffic of `packets` that pass `filter`, by net id.
pub fn entity_traffic<'a>(
    packets: impl IntoIterator<Item = &'a JournalPacket>,
    filter: &PacketFilter,
) -> BTreeMap<u32, EntityTraffic> {
    let mut out: BTreeMap<u32, EntityTraffic> = BTreeMap::new();
    for p in packets.into_iter().filter(|p| p.matches(filter)) {
        for c in &p.entities {
            if filter.entity.is_none_or(|e| e == c.entity) {
                out.entry(c.entity).or_default().add(c);
            }
        }
    }
    out
}

// ---- describer ---------------------------------------------------------------------------------

/// Builds one frame's tree with a node budget; reads with exact bit positions.
struct Describer<'a> {
    r: BitReader<'a>,
    nodes: usize,
    costs: BTreeMap<u32, EntityCost>,
}

impl<'a> Describer<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            r: BitReader::new(bytes),
            nodes: 1,
            costs: BTreeMap::new(),
        }
    }

    fn budget_left(&self) -> bool {
        self.nodes < MAX_TREE_NODES
    }

    fn push(&mut self, out: &mut Vec<PacketNode>, node: PacketNode) {
        self.nodes += node.count();
        out.push(node);
    }

    /// A varint leaf.
    fn varint(&mut self, field: PacketField) -> Result<(PacketNode, u64), DecodeError> {
        let start = self.r.bit_pos();
        let v = self.r.read_varint()?;
        Ok((PacketNode::leaf(field, self.r.bit_pos() - start, Some(v)), v))
    }

    /// A fixed-width leaf.
    fn bits(&mut self, field: PacketField, width: u32) -> Result<(PacketNode, u64), DecodeError> {
        let v = self.r.read_bits(width)?;
        Ok((PacketNode::leaf(field, width as usize, Some(v)), v))
    }

    /// Skips `n` bits as one leaf.
    fn skip(&mut self, field: PacketField, n: usize) -> Result<PacketNode, DecodeError> {
        let mut left = n;
        while left > 0 {
            let take = left.min(64);
            self.r.read_bits(take as u32)?;
            left -= take;
        }
        Ok(PacketNode::leaf(field, n, None))
    }

    fn cost(&mut self, entity: u32) -> &mut EntityCost {
        self.costs.entry(entity).or_insert(EntityCost {
            entity,
            ..EntityCost::default()
        })
    }

    /// One message of a message list.
    fn message(&mut self, with_seq: bool) -> Result<PacketNode, DecodeError> {
        let start = self.r.bit_pos();
        let mut kids = Vec::with_capacity(6);
        kids.push(self.varint(PacketField::MessageType)?.0);
        let (has, has_target) = self.bits(PacketField::HasTarget, 1)?;
        kids.push(has);
        let mut entity = None;
        if has_target == 1 {
            let (mut node, id) = self.varint(PacketField::Target)?;
            let id = u32::try_from(id).map_err(|_| DecodeError::Invalid("id"))?;
            node.entity = Some(id);
            entity = Some(id);
            kids.push(node);
        }
        if with_seq {
            kids.push(self.varint(PacketField::Seq)?.0);
        }
        let (len_node, len) = self.varint(PacketField::Length)?;
        kids.push(len_node);
        let len = usize::try_from(len).map_err(|_| DecodeError::Invalid("length"))?;
        if len > crate::message::MAX_MESSAGE_BYTES {
            return Err(DecodeError::TooLong {
                len,
                max: crate::message::MAX_MESSAGE_BYTES,
            });
        }
        kids.push(self.skip(PacketField::Payload, len * 8)?);
        let bits = self.r.bit_pos() - start;
        if let Some(id) = entity {
            let c = self.cost(id);
            c.calls += 1;
            c.bits += bits as u64;
        }
        Ok(PacketNode {
            field: PacketField::Message,
            bits,
            value: kids.first().and_then(|k| k.value),
            entity,
            children: kids,
        })
    }

    /// One state record.
    fn record(&mut self) -> Result<PacketNode, DecodeError> {
        let start = self.r.bit_pos();
        let (mut id_node, id) = self.varint(PacketField::RecordId)?;
        let id = u32::try_from(id).map_err(|_| DecodeError::Invalid("id"))?;
        id_node.entity = Some(id);
        let (len_node, body_bits) = self.varint(PacketField::RecordBits)?;
        let body_bits = usize::try_from(body_bits).map_err(|_| DecodeError::Invalid("record bits"))?;
        if body_bits > self.r.remaining_bits() {
            return Err(DecodeError::Truncated {
                at: self.r.bit_pos(),
                needed: body_bits,
            });
        }
        let mut kids = vec![id_node, len_node];
        let mut kind = None;
        if body_bits >= 2 {
            let (node, k) = self.bits(PacketField::RecordKind, 2)?;
            kind = Some(k);
            kids.push(node);
            if body_bits > 2 {
                kids.push(self.skip(PacketField::Body, body_bits - 2)?);
            }
        } else if body_bits > 0 {
            kids.push(self.skip(PacketField::Body, body_bits)?);
        }
        let bits = self.r.bit_pos() - start;
        let c = self.cost(id);
        c.records += 1;
        c.bits += bits as u64;
        Ok(PacketNode {
            field: PacketField::Record,
            bits,
            value: kind,
            entity: Some(id),
            children: kids,
        })
    }

    /// A count prefix and that many items, each pushed while the node budget lasts. Returns the
    /// count node and the items in `out`.
    fn list(
        &mut self,
        out: &mut Vec<PacketNode>,
        min_item_bits: usize,
        mut item: impl FnMut(&mut Self) -> Result<PacketNode, DecodeError>,
    ) -> Result<(), DecodeError> {
        let most = self.r.remaining_bits() / min_item_bits.max(1);
        let start = self.r.bit_pos();
        let n = self.r.read_len(most)?;
        let count = PacketNode::leaf(PacketField::Count, self.r.bit_pos() - start, Some(n as u64));
        self.push(out, count);
        for _ in 0..n {
            if !self.budget_left() {
                return Err(DecodeError::Invalid("node budget"));
            }
            let node = item(self)?;
            self.push(out, node);
        }
        Ok(())
    }

    fn body(&mut self, tag: u8, out: &mut Vec<PacketNode>) -> Result<(), DecodeError> {
        match tag {
            TAG_UMSG | TAG_RUMSG | TAG_CMSG | TAG_TICK | TAG_TICK_RUNS => {
                let tick = self.varint(PacketField::Tick)?.0;
                self.push(out, tick);
                if let Some(form) = crate::runtime::tick_removal_form(tag) {
                    let start = self.r.bit_pos();
                    crate::replication::validate_state_section_as(&mut self.r, form)?;
                    let node = PacketNode::leaf(PacketField::Section, self.r.bit_pos() - start, None);
                    self.push(out, node);
                }
                let with_seq = tag == TAG_UMSG;
                self.list(out, 17, |d| d.message(with_seq))?;
                if tag == TAG_CMSG {
                    let start = self.r.bit_pos();
                    let mut ids = Vec::new();
                    self.list(&mut ids, 8, |d| {
                        let (mut node, id) = d.varint(PacketField::ResyncId)?;
                        node.entity = u32::try_from(id).ok();
                        Ok(node)
                    })?;
                    let node = PacketNode {
                        field: PacketField::Resync,
                        bits: self.r.bit_pos() - start,
                        value: None,
                        entity: None,
                        children: ids,
                    };
                    self.nodes += 1;
                    out.push(node);
                }
            }
            TAG_STATE | TAG_STATE_ENTROPY => {
                let tick = self.varint(PacketField::Tick)?.0;
                self.push(out, tick);
                let seq = self.varint(PacketField::Seq)?.0;
                self.push(out, seq);
                let mut flags = 0;
                if tag == TAG_STATE_ENTROPY {
                    let (node, f) = self.bits(PacketField::Flags, 8)?;
                    flags = f;
                    self.push(out, node);
                }
                if flags == 0 {
                    self.list(out, 16, Self::record)?;
                } else {
                    let (len_node, len) = self.varint(PacketField::Length)?;
                    self.push(out, len_node);
                    let len = usize::try_from(len).map_err(|_| DecodeError::Invalid("length"))?;
                    let coded = self.skip(PacketField::Coded, len.saturating_mul(8))?;
                    self.push(out, coded);
                }
            }
            TAG_ACK => {
                let tick = self.varint(PacketField::Tick)?.0;
                self.push(out, tick);
                let rest = self.r.remaining_bits();
                let body = self.skip(PacketField::Body, rest)?;
                self.push(out, body);
            }
            _ => {
                let rest = self.r.remaining_bits();
                let body = self.skip(PacketField::Body, rest)?;
                self.push(out, body);
            }
        }
        Ok(())
    }
}

/// The records of a range-coded state frame, decoded: a [`PacketField::Decoded`] node whose
/// records count the bits before the range coder. `None` when the frame is not range-coded or
/// does not decode.
fn decoded_records(bytes: &[u8], costs: &mut BTreeMap<u32, EntityCost>) -> Option<PacketNode> {
    let frame = crate::entropy::unwrap_frame(bytes).ok()?;
    if matches!(frame.bytes, std::borrow::Cow::Borrowed(_)) {
        return None;
    }
    let mut d = Describer::new(&frame.bytes);
    d.r.read_bits(8).ok()?;
    d.r.read_varint().ok()?;
    d.r.read_varint().ok()?;
    d.r.read_bits(8).ok()?;
    let start = d.r.bit_pos();
    let mut kids = Vec::new();
    // A record that does not decode ends the list; the records before it stay.
    let _ = d.list(&mut kids, 16, Describer::record);
    for (id, c) in d.costs {
        let e = costs.entry(id).or_insert(EntityCost {
            entity: id,
            ..EntityCost::default()
        });
        e.records += c.records;
        e.bits += c.bits;
    }
    Some(PacketNode {
        field: PacketField::Decoded,
        bits: d.r.bit_pos() - start,
        value: None,
        entity: None,
        children: kids,
    })
}

/// Opens one frame into its fields: the root covers every bit of `bytes`, and the entities it
/// carries come with their shares, ordered by net id. Never panics: what does not decode is one
/// [`PacketField::Undecoded`] leaf.
#[must_use]
pub fn describe_frame(bytes: &[u8]) -> (PacketNode, Vec<EntityCost>) {
    let total = bytes.len() * 8;
    let mut d = Describer::new(bytes);
    let mut kids = Vec::new();
    let mut tag = None;
    let decoded = match d.bits(PacketField::Tag, 8) {
        Ok((node, t)) => {
            let t = t as u8;
            tag = Some(t);
            d.push(&mut kids, node);
            let mut body = Vec::new();
            let ok = d.body(t, &mut body).is_ok();
            kids.append(&mut body);
            ok
        }
        Err(_) => false,
    };
    let covered: usize = kids.iter().map(|k| k.bits).sum();
    let rest = total - covered.min(total);
    if rest > 0 {
        // The trailing bits of a whole decode are the byte padding; otherwise the reader stopped.
        let field = if decoded && rest < 8 {
            PacketField::Padding
        } else {
            PacketField::Undecoded
        };
        kids.push(PacketNode::leaf(field, rest, None));
    }
    let mut costs = std::mem::take(&mut d.costs);
    if tag == Some(TAG_STATE_ENTROPY)
        && let Some(node) = decoded_records(bytes, &mut costs)
    {
        kids.push(node);
    }
    let root = PacketNode {
        field: PacketField::Frame,
        bits: total,
        value: tag.map(u64::from),
        entity: None,
        children: kids,
    };
    (root, costs.into_values().collect())
}

// ---- taps --------------------------------------------------------------------------------------

/// `PreUpdate`, after the transport filled the inbox and before [`NetSet::Receive`] reads it.
pub fn journal_inbox(world: &mut World) {
    tap(world, PacketDirection::Received);
}

/// `PostUpdate`, in [`NetSet::Flush`] before the transport sends the outbox.
pub fn journal_outbox(world: &mut World) {
    tap(world, PacketDirection::Sent);
}

fn tap(world: &mut World, direction: PacketDirection) {
    if !world.get_resource::<PacketJournal>().is_some_and(|j| j.enabled) {
        return;
    }
    let _span = tracing::trace_span!("net_packet_journal", direction = direction.name()).entered();
    world.resource_scope::<PacketJournal, _>(|world, mut journal| {
        let Some(node) = world.get_resource::<NetNode>() else {
            return;
        };
        let frames: &[Datagram] = match direction {
            PacketDirection::Sent => &node.outbox,
            PacketDirection::Received => &node.inbox,
        };
        for d in frames {
            journal.record(d.peer.0, direction, d.channel, &d.bytes);
        }
        if direction == PacketDirection::Sent {
            journal.frames += 1;
        }
    });
}

/// Adds a [`PacketJournal`] (disabled) and its two taps around the transport. Add it after
/// [`crate::NetPlugin`] and [`crate::NetLinkPlugin`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PacketJournalPlugin;

impl Plugin for PacketJournalPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PacketJournal>();
        app.add_systems(
            PreUpdate,
            journal_inbox
                .after(crate::link::net_link_receive)
                .before(NetSet::Receive),
        );
        app.add_systems(
            PostUpdate,
            journal_outbox
                .in_set(NetSet::Flush)
                .before(crate::link::net_link_flush),
        );
    }
}

#[cfg(test)]
mod tests;
