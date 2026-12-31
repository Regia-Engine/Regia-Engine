// SPDX-License-Identifier: MPL-2.0
//! Reliable messages that survive a host migration (spec 120 § 10.5; ADR-16169).
//!
//! A reliable channel is reliable on one connection. When the host is lost, the messages it had
//! not delivered, and the ones its clients had sent it but it had not applied, go with it. A
//! client resuming to the promoted successor opens a new connection. This layer numbers the
//! messages a game wants carried across that hand-off and keeps enough on both sides that every
//! one of them is **delivered exactly once** or **reported lost** with a [`ReliableEvent`]. Nothing
//! is dropped or repeated without a report.
//!
//! - **Client to host.** [`ReliableClient::send`] numbers a message and keeps it until the host
//!   acknowledges it *durably*. A host acknowledges a message only once its effect is in a tick
//!   that every successor's shadow world has applied ([`ReliableHost::set_durable`],
//!   [`crate::migration::JournalHost::durable`]), so whichever successor promotes holds it. After
//!   the resume the client sends everything it still keeps again. The promoted host takes from
//!   its own shadow world how far each client's messages were applied, drops the replays it
//!   already holds, and applies the rest in order.
//! - **Host to client.** [`ReliableHost::send`] numbers a message per client and retains it in the
//!   [`DeliveryLedger`] until the client acknowledges it, up to
//!   [`ReliableConfig::max_retained_bytes`] per client. The ledger travels in the successor
//!   journal with the world state ([`ReliableHost::journal_events`], [`ReliableHost::journal_full`],
//!   [`DeliveryShadow`]), so it is exactly as far along as the shadow world. The promoted host
//!   delivers again what the client did not receive. A message past the retention budget that
//!   the client did not receive is reported lost. A message the client received from the old
//!   host after the tick the shadow world reached is reported rewound: the match continues from a
//!   state that did not send it.
//!
//! The module is sans-IO. Both sides hand out payloads to send on a reliable ordered channel
//! (`Channel::GAME_RPC`) and take the payloads that arrive; [`is_reliable_payload`] tells them
//! from the hand-off's and the journal's by the first byte.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::connection::SendError;
use crate::migration::{ShadowWorld, WorldDigest};
use crate::session::PeerId;
use crate::status::NetAgentState;
use crate::wire::{WireError, WireReader, WireWriter};

/// Default [`ReliableConfig::max_message_bytes`].
pub const RELIABLE_MAX_MESSAGE_BYTES: usize = 1024;
/// Default [`ReliableConfig::max_unacked`]: messages one side keeps unacknowledged per peer.
pub const RELIABLE_MAX_UNACKED: usize = 256;
/// The largest [`ReliableConfig::max_message_bytes`] a side accepts, bytes.
pub const MAX_RELIABLE_MESSAGE_BYTES: usize = 4 * 1024;
/// Default [`ReliableConfig::max_retained_bytes`]: host-to-client bytes the ledger retains, all
/// clients together, for delivery after a migration.
pub const RELIABLE_MAX_RETAINED_BYTES: usize = 6 * 1024;
/// Ticks of `(tick, applied)` history a host keeps per client while successors lag.
const MAX_ACK_HISTORY: usize = 4096;
/// Bytes a retained message costs in the ledger besides its body.
const RETAINED_OVERHEAD_BYTES: usize = 10;
/// Peers a [`DeliveryLedger`] holds at most.
pub const MAX_LEDGER_PEERS: usize = 128;
/// The largest encoded [`DeliveryLedger`], bytes. It rides the journal's events blob, which
/// holds at most `MAX_JOURNAL_RECORD_BYTES` (16 KiB) with the game's own events.
pub const MAX_LEDGER_BYTES: usize = 12 * 1024;
/// Gaps in the retained messages one verdict reports; past them the rest of the stream is one
/// more lost range and is not delivered again.
const MAX_VERDICT_RANGES: usize = 64;
/// Ranges a verdict carries at most: the gaps and the tail after them.
const VERDICT_RANGES_CAP: usize = MAX_VERDICT_RANGES + 1;
/// The largest message number a payload may name. A stream never counts this far, and every sum
/// of a number below it and a count stays inside `u64`.
const MAX_WIRE_SEQ: u64 = 1 << 62;
/// The largest number a [`DeliveryLedger`] entry may hold: above [`MAX_WIRE_SEQ`], so a host
/// that continues a client's stream from the largest number it accepted still writes a ledger its
/// successors read.
const MAX_LEDGER_SEQ: u64 = 1 << 63;
/// A ledger's version and its two counts.
const LEDGER_HEADER_BYTES: usize = 5;
/// One peer's id, three numbers and retained count.
const LEDGER_PEER_BYTES: usize = 30;

const KIND_DATA: u8 = 0x4B;
const KIND_ACK: u8 = 0x4C;
const KIND_RESUME: u8 = 0x4D;
const KIND_VERDICT: u8 = 0x4E;
const LEDGER_VERSION: u8 = 1;
const EVENTS_NO_LEDGER: u8 = 0;
const EVENTS_LEDGER_DELTA: u8 = 1;

/// Whether `bytes` is a reliable-layer payload (by its first byte). The kinds do not overlap the
/// hand-off's ([`crate::handoff::is_handoff_payload`]) or the journal's
/// ([`crate::migration::is_journal_payload`]).
pub fn is_reliable_payload(bytes: &[u8]) -> bool {
    matches!(bytes.first(), Some(&(KIND_DATA..=KIND_VERDICT)))
}

/// Limits of the reliable layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliableConfig {
    /// The largest message body, bytes.
    pub max_message_bytes: usize,
    /// Messages a side keeps unacknowledged per peer; a send past it is refused
    /// ([`ReliableError::Full`]) until acknowledgments arrive.
    pub max_unacked: usize,
    /// Host-to-client bytes retained in the ledger, all clients together, for delivery after a
    /// migration (each message costs its body and 10 bytes). A message that does not fit is sent
    /// but not retained: lost with the host if it was still on its way, and then reported.
    pub max_retained_bytes: usize,
}

impl ReliableConfig {
    /// The configuration with every limit in its accepted range: messages at most
    /// [`MAX_RELIABLE_MESSAGE_BYTES`], at least one unacknowledged message, and a retention
    /// budget that leaves the ledger room for its peers under [`MAX_LEDGER_BYTES`].
    pub fn sanitized(mut self) -> Self {
        self.max_message_bytes = self.max_message_bytes.clamp(1, MAX_RELIABLE_MESSAGE_BYTES);
        self.max_unacked = self.max_unacked.clamp(1, usize::from(u16::MAX));
        self.max_retained_bytes = self.max_retained_bytes.min(MAX_LEDGER_BYTES / 2);
        self
    }
}

impl Default for ReliableConfig {
    fn default() -> Self {
        Self {
            max_message_bytes: RELIABLE_MAX_MESSAGE_BYTES,
            max_unacked: RELIABLE_MAX_UNACKED,
            max_retained_bytes: RELIABLE_MAX_RETAINED_BYTES,
        }
    }
}

/// Why a reliable-layer call or payload was refused. [`Self::code`] is the agent-protocol code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReliableError {
    /// The message is longer than [`ReliableConfig::max_message_bytes`].
    #[error("reliable message of {len} bytes exceeds {max}")]
    TooLarge {
        /// Message length.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// [`ReliableConfig::max_unacked`] messages are waiting for an acknowledgment.
    #[error("{0} reliable messages are unacknowledged")]
    Full(usize),
    /// The peer is not one the host knows.
    #[error("peer {0} is not known to the reliable layer")]
    UnknownPeer(u32),
    /// A payload this side does not take (a client's verdict at the host, for example).
    #[error("unexpected reliable payload")]
    Unexpected,
    /// A message arrived too far ahead of the next one expected.
    #[error("reliable message {seq} arrived with {expected} expected")]
    Gap {
        /// The message's number.
        seq: u64,
        /// The next number expected.
        expected: u64,
    },
    /// A resume of streams that are not the ones the host continues: the host applied messages
    /// up to `applied`, and the client says it only ever sent `sent`. The client started anew
    /// under a known id (its process restarted, for example). Nothing changed on this side: call
    /// [`ReliableHost::remove_peer`] and [`ReliableHost::add_peer`] to give it fresh streams.
    #[error("the resume is of other streams: applied through {applied}, the client sent {sent}")]
    Mismatch {
        /// The newest client message the host applied.
        applied: u64,
        /// The newest message the client says it sent.
        sent: u64,
    },
    /// The payload or ledger did not decode.
    #[error("malformed reliable payload: {0}")]
    Malformed(WireError),
}

impl ReliableError {
    /// The agent-protocol code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "reliable_too_large",
            Self::Full(_) => "reliable_full",
            Self::UnknownPeer(_) => "reliable_unknown_peer",
            Self::Unexpected => "reliable_unexpected",
            Self::Gap { .. } => "reliable_gap",
            Self::Mismatch { .. } => "reliable_mismatch",
            Self::Malformed(_) => "reliable_malformed",
        }
    }
}

impl From<WireError> for ReliableError {
    fn from(e: WireError) -> Self {
        Self::Malformed(e)
    }
}

/// Which way a reported message was going.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// From the client to the host.
    ToHost,
    /// From the host to the client.
    ToClient,
}

/// What the reliable layer reports to the game across a migration. Ranges are inclusive message
/// numbers of the stream named by `direction` (the host's events name the client in `peer`; a
/// client's events have `peer: None`). A host's event repeats numbers the client's resume named,
/// which a faulty or hostile client can make as large as it likes: compare with a range's ends, do
/// not loop over its numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReliableEvent {
    /// Messages no host holds any more: they will never be delivered.
    Lost {
        /// The client whose stream it is (host side), `None` on the client.
        peer: Option<PeerId>,
        /// The stream.
        direction: Direction,
        /// First lost number.
        first: u64,
        /// Last lost number.
        last: u64,
    },
    /// Host-to-client messages the client received from the old host after the tick the
    /// promoted host continues from: the match's state no longer includes sending them.
    Rewound {
        /// The client (host side), `None` on the client.
        peer: Option<PeerId>,
        /// First rewound number.
        first: u64,
        /// Last rewound number.
        last: u64,
    },
    /// The client resumed to this host and the streams were matched up.
    Resumed {
        /// The client (host side), `None` on the client.
        peer: Option<PeerId>,
        /// Host-to-client messages delivered again from the ledger.
        redelivered: u64,
    },
}

/// Counters of one side of the reliable layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliableCounters {
    /// Messages numbered and queued.
    pub sent: u64,
    /// Messages handed to the game, each once.
    pub delivered: u64,
    /// Messages that arrived again and were dropped (replays after a resume).
    pub duplicates: u64,
    /// Messages sent again after a resume.
    pub redelivered: u64,
    /// Messages reported lost.
    pub lost: u64,
    /// Messages reported rewound.
    pub rewound: u64,
    /// Resumes matched up.
    pub resumes: u64,
    /// Host-to-client messages sent without a place in the ledger (over the retention budget).
    pub unretained: u64,
    /// Payloads refused ([`ReliableError`]).
    pub refused: u64,
}

/// One client's streams as the host's world state knows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerLedger {
    /// Every message from the client numbered up to this one has been applied.
    pub applied: u64,
    /// The newest number the host gave a message to the client.
    pub sent: u64,
    /// The client acknowledged receiving every message up to this one.
    pub acked: u64,
    /// Messages to the client after `acked` that the ledger retains, ascending by number.
    pub retained: Vec<(u64, Vec<u8>)>,
}

impl PeerLedger {
    fn retained_bytes(&self) -> usize {
        self.retained
            .iter()
            .map(|(_, b)| b.len() + RETAINED_OVERHEAD_BYTES)
            .sum()
    }

    fn write(&self, w: &mut WireWriter, new_after: u64) -> Result<(), WireError> {
        w.u64(self.applied);
        w.u64(self.sent);
        w.u64(self.acked);
        let new: Vec<&(u64, Vec<u8>)> = self.retained.iter().filter(|(s, _)| *s > new_after).collect();
        w.u16(new.len().min(usize::from(u16::MAX)) as u16);
        for (seq, body) in new.into_iter().take(usize::from(u16::MAX)) {
            w.u64(*seq);
            w.bytes_u16(body, MAX_RELIABLE_MESSAGE_BYTES)?;
        }
        Ok(())
    }

    /// Reads one entry's numbers and the retained messages it carries, appending them after the
    /// ones kept already and dropping every one the client acknowledged.
    fn read_into(&mut self, r: &mut WireReader<'_>) -> Result<(), WireError> {
        let applied = r.u64()?;
        let sent = r.u64()?;
        let acked = r.u64()?;
        if acked > sent {
            return Err(WireError::Invalid("delivery ledger acked past sent"));
        }
        if applied > MAX_LEDGER_SEQ || sent > MAX_LEDGER_SEQ {
            return Err(WireError::Invalid("delivery ledger number"));
        }
        let n = usize::from(r.u16()?);
        // A delta can name a message a full state carried already; it is kept once.
        let held_through = self.retained.last().map_or(0, |(s, _)| *s);
        let mut last = 0u64;
        let mut new = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            let seq = r.u64()?;
            if seq <= last || seq <= acked || seq > sent {
                return Err(WireError::Invalid("delivery ledger retained order"));
            }
            last = seq;
            let body = r.bytes_u16(MAX_RELIABLE_MESSAGE_BYTES)?;
            if seq > held_through {
                new.push((seq, body.to_vec()));
            }
        }
        self.applied = applied;
        self.sent = sent;
        self.acked = acked;
        self.retained.retain(|(s, _)| *s > acked && *s <= sent);
        self.retained.extend(new);
        Ok(())
    }
}

/// The host's side of every client's streams: what a promoted host needs to continue them. It
/// travels in the successor journal with the world state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryLedger {
    peers: BTreeMap<PeerId, PeerLedger>,
}

impl DeliveryLedger {
    /// An empty ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// One client's streams.
    pub fn peer(&self, peer: PeerId) -> Option<&PeerLedger> {
        self.peers.get(&peer)
    }

    /// Every client's streams, by id.
    pub fn peers(&self) -> impl Iterator<Item = (PeerId, &PeerLedger)> {
        self.peers.iter().map(|(p, l)| (*p, l))
    }

    /// Whether no client is in the ledger.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// The ledger's bytes. Fails past [`MAX_LEDGER_PEERS`] or [`MAX_LEDGER_BYTES`].
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let entries: Vec<(PeerId, &PeerLedger)> = self.peers.iter().map(|(p, l)| (*p, l)).collect();
        encode_ledger(&BTreeSet::new(), &entries, |_| 0)
    }

    /// The size [`Self::encode`] would give, limit aside.
    fn encoded_len(&self) -> usize {
        LEDGER_HEADER_BYTES
            + self
                .peers
                .values()
                .map(|l| LEDGER_PEER_BYTES + l.retained_bytes())
                .sum::<usize>()
    }

    /// Decodes a ledger. Every count and length is capped before anything is stored, and the
    /// numbers must be consistent (retained messages ascending, after `acked`, at most `sent`).
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut ledger = Self::default();
        ledger.apply_delta(bytes)?;
        Ok(ledger)
    }

    /// Applies a delta ([`split_journal_events`]): the peers it removes, and the numbers and newly
    /// retained messages of the peers it names. A whole ledger is a delta from an empty one. On
    /// error the ledger is left as it was. A delta that would leave a ledger too large to encode
    /// ([`MAX_LEDGER_BYTES`]) is an error: the deltas of a host add up to its own ledger.
    pub fn apply_delta(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        if bytes.len() > MAX_LEDGER_BYTES {
            return Err(WireError::TooLong {
                len: bytes.len(),
                max: MAX_LEDGER_BYTES,
            });
        }
        let mut r = WireReader::new(bytes);
        if r.u8()? != LEDGER_VERSION {
            return Err(WireError::Invalid("delivery ledger version"));
        }
        let removed = usize::from(r.u16()?);
        if removed > MAX_LEDGER_PEERS {
            return Err(WireError::TooLong {
                len: removed,
                max: MAX_LEDGER_PEERS,
            });
        }
        let mut next = self.clone();
        for _ in 0..removed {
            next.peers.remove(&PeerId(r.u32()?));
        }
        let count = usize::from(r.u16()?);
        if count > MAX_LEDGER_PEERS {
            return Err(WireError::TooLong {
                len: count,
                max: MAX_LEDGER_PEERS,
            });
        }
        let mut seen = Vec::with_capacity(count);
        for _ in 0..count {
            let peer = PeerId(r.u32()?);
            if seen.contains(&peer) {
                return Err(WireError::Invalid("delivery ledger peer twice"));
            }
            seen.push(peer);
            next.peers.entry(peer).or_default().read_into(&mut r)?;
            if next.peers.len() > MAX_LEDGER_PEERS {
                return Err(WireError::TooLong {
                    len: next.peers.len(),
                    max: MAX_LEDGER_PEERS,
                });
            }
        }
        r.finish()?;
        let len = next.encoded_len();
        if len > MAX_LEDGER_BYTES {
            return Err(WireError::TooLong {
                len,
                max: MAX_LEDGER_BYTES,
            });
        }
        *self = next;
        Ok(())
    }
}

/// Encodes the peers `removed` and the `entries`, each with the retained messages numbered after
/// `new_after(peer)`.
fn encode_ledger(
    removed: &BTreeSet<PeerId>,
    entries: &[(PeerId, &PeerLedger)],
    new_after: impl Fn(PeerId) -> u64,
) -> Result<Vec<u8>, WireError> {
    for n in [removed.len(), entries.len()] {
        if n > MAX_LEDGER_PEERS {
            return Err(WireError::TooLong {
                len: n,
                max: MAX_LEDGER_PEERS,
            });
        }
    }
    let mut w = WireWriter::with_capacity(LEDGER_HEADER_BYTES + entries.len() * LEDGER_PEER_BYTES);
    w.u8(LEDGER_VERSION);
    w.u16(removed.len() as u16);
    for peer in removed {
        w.u32(peer.0);
    }
    w.u16(entries.len() as u16);
    for (peer, l) in entries {
        w.u32(peer.0);
        l.write(&mut w, new_after(*peer))?;
    }
    let bytes = w.finish_checked()?;
    if bytes.len() > MAX_LEDGER_BYTES {
        return Err(WireError::TooLong {
            len: bytes.len(),
            max: MAX_LEDGER_BYTES,
        });
    }
    Ok(bytes)
}

/// How far the successors' shadow worlds are: what the host may acknowledge to its clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Durable {
    /// No successor: nothing to migrate to, so whatever the host applied is acknowledged.
    NoSuccessor,
    /// Every successor's shadow has applied this tick.
    Through(u64),
    /// A successor has acknowledged nothing yet: acknowledge nothing new.
    Nothing,
}

#[derive(Debug, Default)]
struct HostPeer {
    ledger: PeerLedger,
    /// The newest client-to-host number received in order; `ledger.applied` follows it as the
    /// game takes the messages ([`ReliableHost::poll_message`]).
    received: u64,
    /// `(tick, applied)` at the ends of ticks the applied number changed, oldest first.
    history: VecDeque<(u64, u64)>,
    /// The applied number last acknowledged to the client.
    acked_to_peer: u64,
    /// A promoted host waits for the client's resume before it numbers anything for it.
    awaiting_resume: bool,
    /// Messages the game sent the client while it had not resumed yet.
    held: Vec<Vec<u8>>,
    /// Messages that arrived ahead of the next one expected.
    ahead: BTreeMap<u64, Vec<u8>>,
}

/// The host's side of the reliable layer: one per server (listen or promoted).
#[derive(Debug)]
pub struct ReliableHost {
    config: ReliableConfig,
    peers: BTreeMap<PeerId, HostPeer>,
    out: VecDeque<(PeerId, Vec<u8>)>,
    delivered: VecDeque<(PeerId, u64, Vec<u8>)>,
    events: VecDeque<ReliableEvent>,
    counters: ReliableCounters,
    /// Clients whose ledger entry changed since the last journaled delta.
    changed: BTreeSet<PeerId>,
    /// Clients removed since the last journaled delta. One that joined again stays in it: a delta
    /// removes before it adds, so the successors drop the old streams first.
    removed: BTreeSet<PeerId>,
    /// Clients the successors hold from the deltas so far; at most [`MAX_LEDGER_PEERS`].
    carried: BTreeSet<PeerId>,
    /// Clients owed an acknowledgment of `HostPeer::acked_to_peer`. One is owed at most, however
    /// long the transport refuses it.
    acks_owed: BTreeSet<PeerId>,
    /// A payload the transport can never carry was logged.
    unsendable_told: bool,
    /// Per client, the newest retained message a journaled delta carried.
    journaled: BTreeMap<PeerId, u64>,
}

impl ReliableHost {
    /// A host with no clients yet.
    /// The configuration is [`ReliableConfig::sanitized`] first.
    pub fn new(config: ReliableConfig) -> Self {
        Self {
            config: config.sanitized(),
            peers: BTreeMap::new(),
            out: VecDeque::new(),
            delivered: VecDeque::new(),
            events: VecDeque::new(),
            counters: ReliableCounters::default(),
            changed: BTreeSet::new(),
            removed: BTreeSet::new(),
            carried: BTreeSet::new(),
            acks_owed: BTreeSet::new(),
            unsendable_told: false,
            journaled: BTreeMap::new(),
        }
    }

    /// A promoted host continuing the streams of `ledger` (the promoted shadow world's,
    /// [`DeliveryShadow::into_parts`]). Each client in it is matched up when its resume arrives;
    /// what the game sends it before then is held and numbered after. Clients resume while the
    /// successor's server is only armed, so their resumes arrive before this host exists: keep
    /// the messages the armed server receives, in order, and pass them to [`Self::on_payload`]
    /// first. A client sends its resume once. A held message is in no
    /// ledger yet, so it is gone without a report when this host is lost too before the client
    /// resumed. Remove a client that does not come back ([`Self::awaiting_resume`],
    /// [`Self::remove_peer`]).
    pub fn promoted(config: ReliableConfig, ledger: DeliveryLedger) -> Self {
        let mut host = Self::new(config);
        for (peer, l) in ledger.peers {
            let applied = l.applied;
            // A successor of this host starts from its full state, which carries these.
            host.journaled
                .insert(peer, l.retained.last().map_or(0, |(s, _)| *s));
            host.changed.insert(peer);
            host.carried.insert(peer);
            host.peers.insert(
                peer,
                HostPeer {
                    ledger: l,
                    received: applied,
                    acked_to_peer: applied,
                    awaiting_resume: true,
                    ..HostPeer::default()
                },
            );
        }
        host
    }

    /// The configuration.
    pub fn config(&self) -> &ReliableConfig {
        &self.config
    }

    /// Adds a client with fresh streams (a new player). A known client is left as it is.
    /// Refused past [`MAX_LEDGER_PEERS`] clients.
    pub fn add_peer(&mut self, peer: PeerId) -> Result<(), ReliableError> {
        if self.peers.contains_key(&peer) {
            return Ok(());
        }
        if self.peers.len() >= MAX_LEDGER_PEERS {
            return Err(ReliableError::Full(self.peers.len()));
        }
        self.peers.insert(peer, HostPeer::default());
        self.journaled.insert(peer, 0);
        self.changed.insert(peer);
        Ok(())
    }

    /// Removes a client that left the match; what was queued for it is dropped. Messages of its
    /// that arrived before still come out of [`Self::poll_message`]. A client that connects to
    /// this same host again without a migration has new streams: remove it, add it again, and
    /// give it a new [`ReliableClient`].
    pub fn remove_peer(&mut self, peer: PeerId) {
        if self.peers.remove(&peer).is_some() {
            self.out.retain(|(p, _)| *p != peer);
            self.changed.remove(&peer);
            self.journaled.remove(&peer);
            self.acks_owed.remove(&peer);
            // Number 0 marks nothing applied: these belong to streams that are over, and the
            // client may join again under the same id before the game takes them.
            for (p, seq, _) in &mut self.delivered {
                if *p == peer {
                    *seq = 0;
                }
            }
            self.removed.insert(peer);
            if self.removed.len() > MAX_LEDGER_PEERS {
                // Clients no delta carried need no removal.
                self.removed.retain(|p| self.carried.contains(p));
            }
        }
    }

    fn retained_total(&self) -> usize {
        self.peers.values().map(|p| p.ledger.retained_bytes()).sum()
    }

    /// Whether the client is known and, on a promoted host, has resumed.
    pub fn is_ready(&self, peer: PeerId) -> bool {
        self.peers.get(&peer).is_some_and(|p| !p.awaiting_resume)
    }

    /// The clients a promoted host still waits on.
    pub fn awaiting_resume(&self) -> Vec<PeerId> {
        self.peers
            .iter()
            .filter(|(_, p)| p.awaiting_resume)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Queues `bytes` for `peer`. Refused when too large, when the client has
    /// [`ReliableConfig::max_unacked`] messages unacknowledged, or for an unknown client. A
    /// promoted host holds it until the client resumed and numbers it then.
    pub fn send(&mut self, peer: PeerId, bytes: &[u8]) -> Result<(), ReliableError> {
        if bytes.len() > self.config.max_message_bytes {
            return Err(ReliableError::TooLarge {
                len: bytes.len(),
                max: self.config.max_message_bytes,
            });
        }
        let max_unacked = self.config.max_unacked;
        let p = self
            .peers
            .get_mut(&peer)
            .ok_or(ReliableError::UnknownPeer(peer.0))?;
        let unacked = p.ledger.sent.saturating_sub(p.ledger.acked) as usize + p.held.len();
        if unacked >= max_unacked {
            return Err(ReliableError::Full(unacked));
        }
        if p.awaiting_resume {
            p.held.push(bytes.to_vec());
            return Ok(());
        }
        self.number(peer, bytes.to_vec());
        Ok(())
    }

    fn number(&mut self, peer: PeerId, body: Vec<u8>) {
        let room = self
            .config
            .max_retained_bytes
            .saturating_sub(self.retained_total());
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        let seq = p.ledger.sent + 1;
        p.ledger.sent = seq;
        let payload = encode_data(seq, &body);
        if body.len() + RETAINED_OVERHEAD_BYTES <= room {
            p.ledger.retained.push((seq, body));
        } else {
            self.counters.unretained += 1;
        }
        self.counters.sent += 1;
        self.changed.insert(peer);
        self.out.push_back((peer, payload));
    }

    /// Takes one reliable-layer payload from `peer`.
    pub fn on_payload(&mut self, peer: PeerId, bytes: &[u8]) -> Result<(), ReliableError> {
        let result = self.take(peer, bytes);
        if result.is_err() {
            self.counters.refused += 1;
        }
        result
    }

    fn take(&mut self, peer: PeerId, bytes: &[u8]) -> Result<(), ReliableError> {
        if !self.peers.contains_key(&peer) {
            return Err(ReliableError::UnknownPeer(peer.0));
        }
        match decode(bytes)? {
            Msg::Data { seq, body } => self.take_data(peer, seq, body),
            Msg::Ack { through } => {
                if let Some(p) = self.peers.get_mut(&peer)
                    && !p.awaiting_resume
                {
                    let through = through.min(p.ledger.sent);
                    if through > p.ledger.acked {
                        p.ledger.acked = through;
                        p.ledger.retained.retain(|(s, _)| *s > through);
                        self.changed.insert(peer);
                    }
                }
                Ok(())
            }
            Msg::Resume {
                received,
                sent,
                first_kept,
            } => self.take_resume(peer, received, sent, first_kept),
            Msg::Verdict { .. } => Err(ReliableError::Unexpected),
        }
    }

    fn take_data(&mut self, peer: PeerId, seq: u64, body: &[u8]) -> Result<(), ReliableError> {
        let max_ahead = self.config.max_unacked as u64;
        let Some(p) = self.peers.get_mut(&peer) else {
            return Err(ReliableError::UnknownPeer(peer.0));
        };
        if p.awaiting_resume {
            // A resumed client's resume goes first on the ordered channel.
            return Err(ReliableError::Unexpected);
        }
        let expected = p.received + 1;
        if seq < expected {
            self.counters.duplicates += 1;
            return Ok(());
        }
        if seq > expected {
            if seq - expected > max_ahead {
                return Err(ReliableError::Gap { seq, expected });
            }
            p.ahead.entry(seq).or_insert_with(|| body.to_vec());
            return Ok(());
        }
        p.received = seq;
        self.delivered.push_back((peer, seq, body.to_vec()));
        self.counters.delivered += 1;
        while let Some(next) = p.ahead.remove(&(p.received + 1)) {
            p.received += 1;
            self.delivered.push_back((peer, p.received, next));
            self.counters.delivered += 1;
        }
        Ok(())
    }

    fn take_resume(
        &mut self,
        peer: PeerId,
        received: u64,
        sent: u64,
        first_kept: u64,
    ) -> Result<(), ReliableError> {
        let Some(p) = self.peers.get_mut(&peer) else {
            return Err(ReliableError::UnknownPeer(peer.0));
        };
        if !p.awaiting_resume {
            return Err(ReliableError::Unexpected);
        }
        if sent < p.ledger.applied {
            return Err(ReliableError::Mismatch {
                applied: p.ledger.applied,
                sent,
            });
        }
        p.awaiting_resume = false;
        let who = Some(peer);
        let applied_before = p.ledger.applied;
        let host_sent = p.ledger.sent;
        // Client to host: the client no longer keeps what it sent before `first_kept`; whatever
        // of that this host's world does not hold is gone.
        if first_kept > applied_before + 1 {
            let last = first_kept - 1;
            self.events.push_back(ReliableEvent::Lost {
                peer: who,
                direction: Direction::ToHost,
                first: applied_before + 1,
                last,
            });
            self.counters.lost = self.counters.lost.saturating_add(last - applied_before);
            p.ledger.applied = last;
            p.received = last;
        }
        // Host to client.
        let mut lost: Vec<(u64, u64)> = Vec::new();
        let mut redelivered = 0u64;
        if received > host_sent {
            self.events.push_back(ReliableEvent::Rewound {
                peer: who,
                first: host_sent + 1,
                last: received,
            });
            self.counters.rewound = self.counters.rewound.saturating_add(received - host_sent);
            p.ledger.sent = received;
            p.ledger.retained.clear();
        } else {
            let mut next = received + 1;
            let mut again = Vec::new();
            for (seq, body) in &p.ledger.retained {
                if *seq <= received {
                    continue;
                }
                if *seq > next {
                    if lost.len() >= MAX_VERDICT_RANGES {
                        // No room for another gap: everything from `next` on is reported lost
                        // below and none of it is delivered again, so no number is both.
                        break;
                    }
                    push_range(&mut lost, next, seq - 1);
                }
                again.push(encode_data(*seq, body));
                next = seq + 1;
            }
            if next <= host_sent {
                push_range(&mut lost, next, host_sent);
            }
            redelivered = again.len() as u64;
            for payload in again {
                self.out.push_back((peer, payload));
            }
            for (first, last) in &lost {
                self.events.push_back(ReliableEvent::Lost {
                    peer: who,
                    direction: Direction::ToClient,
                    first: *first,
                    last: *last,
                });
                self.counters.lost = self.counters.lost.saturating_add(last - first + 1);
            }
        }
        p.ledger.acked = p.ledger.acked.max(received.min(p.ledger.sent));
        let acked = p.ledger.acked;
        p.ledger.retained.retain(|(s, _)| *s > acked);
        p.acked_to_peer = p.acked_to_peer.min(applied_before);
        p.history.clear();
        // Nothing was queued for this client before its resume, so the verdict at the front of the
        // queue goes out before the redelivered messages, which follow in number order.
        let verdict = encode_verdict(applied_before, host_sent, &lost);
        self.out.push_front((peer, verdict));
        let held = std::mem::take(&mut p.held);
        self.counters.redelivered += redelivered;
        self.counters.resumes += 1;
        self.events.push_back(ReliableEvent::Resumed {
            peer: who,
            redelivered,
        });
        self.changed.insert(peer);
        for body in held {
            self.number(peer, body);
        }
        Ok(())
    }

    /// Acknowledges to every client what the successors hold: the messages the game had taken by
    /// the end of the journaled tick `durable` names ([`crate::migration::JournalHost::durable`]).
    /// Call once per tick after [`Self::journal_events`].
    pub fn set_durable(&mut self, durable: Durable) {
        for (peer, p) in &mut self.peers {
            if p.awaiting_resume {
                continue;
            }
            let target = match durable {
                Durable::NoSuccessor => {
                    p.history.clear();
                    p.ledger.applied
                }
                Durable::Nothing => continue,
                Durable::Through(tick) => {
                    // Keep the newest entry at or before `tick`; older ones are no longer needed.
                    while p.history.len() > 1 && p.history.get(1).is_some_and(|(t, _)| *t <= tick) {
                        p.history.pop_front();
                    }
                    match p.history.front() {
                        Some((t, a)) if *t <= tick => *a,
                        _ => continue,
                    }
                }
            };
            if target > p.acked_to_peer {
                p.acked_to_peer = target;
                self.acks_owed.insert(*peer);
            }
        }
    }

    /// The ledger now, as the world state after the current tick holds it.
    pub fn ledger(&self) -> DeliveryLedger {
        DeliveryLedger {
            peers: self.peers.iter().map(|(p, h)| (*p, h.ledger.clone())).collect(),
        }
    }

    /// The events blob to journal for `tick`, just stepped: `events` with the ledger's changes
    /// since the last call in front (the changed clients' numbers and the messages retained
    /// since; one byte when nothing changed). Call it after the step, with every message the
    /// game took from [`Self::poll_message`] so far applied to the world in this tick or an
    /// earlier one, and pass the result to [`crate::migration::JournalHost::record_tick`] for
    /// every tick, in order; a successor's [`DeliveryShadow`] takes the changes off again. The
    /// taken numbers at this point are what a successor that applied `tick` holds.
    pub fn journal_events(&mut self, tick: u64, events: &[u8]) -> Result<Vec<u8>, ReliableError> {
        for p in self.peers.values_mut() {
            let applied = p.ledger.applied;
            if p.history.back().is_none_or(|(_, a)| *a != applied) {
                // Dropping the oldest entry only delays acknowledgments: a durable tick before
                // the oldest kept entry acknowledges nothing.
                if p.history.len() >= MAX_ACK_HISTORY {
                    p.history.pop_front();
                }
                p.history.push_back((tick, applied));
            }
        }
        let mut out = Vec::with_capacity(events.len() + 1);
        if !self.changed.is_empty() || !self.removed.is_empty() {
            let entries: Vec<(PeerId, &PeerLedger)> = self
                .changed
                .iter()
                .filter_map(|p| self.peers.get(p).map(|h| (*p, &h.ledger)))
                .collect();
            let journaled = &self.journaled;
            let delta = encode_ledger(&self.removed, &entries, |p| {
                journaled.get(&p).copied().unwrap_or(0)
            })?;
            for peer in &self.removed {
                self.carried.remove(peer);
            }
            for (peer, l) in &entries {
                self.carried.insert(*peer);
                if let Some(newest) = l.retained.last().map(|(s, _)| *s) {
                    let mark = self.journaled.entry(*peer).or_insert(0);
                    *mark = (*mark).max(newest);
                }
            }
            out.push(EVENTS_LEDGER_DELTA);
            out.extend_from_slice(&(delta.len() as u32).to_le_bytes());
            out.extend_from_slice(&delta);
            self.changed.clear();
            self.removed.clear();
        } else {
            out.push(EVENTS_NO_LEDGER);
        }
        out.extend_from_slice(events);
        Ok(out)
    }

    /// The full-state bytes to journal: `full` with the whole ledger in front. Pass the result to
    /// [`crate::migration::JournalHost::record_full`].
    pub fn journal_full(&self, full: &[u8]) -> Result<Vec<u8>, ReliableError> {
        let ledger = self.ledger().encode()?;
        let mut out = Vec::with_capacity(4 + ledger.len() + full.len());
        out.extend_from_slice(&(ledger.len() as u32).to_le_bytes());
        out.extend_from_slice(&ledger);
        out.extend_from_slice(full);
        Ok(out)
    }

    /// The next payload to send, with its client. Send it on a reliable ordered channel; on
    /// backpressure put it back with [`Self::hold`].
    pub fn poll_out(&mut self) -> Option<(PeerId, Vec<u8>)> {
        if let Some(out) = self.out.pop_front() {
            return Some(out);
        }
        // The verdict of a resume is in the queue, so an acknowledgment never overtakes it.
        let peer = self.acks_owed.pop_first()?;
        let through = self.peers.get(&peer)?.acked_to_peer;
        Some((peer, encode_ack(through)))
    }

    /// Puts back a payload the transport refused; it goes out first next time.
    pub fn hold(&mut self, peer: PeerId, bytes: Vec<u8>) {
        self.out.push_front((peer, bytes));
    }

    /// Payloads waiting to be sent.
    pub fn queued(&self) -> usize {
        self.out.len() + self.acks_owed.len()
    }

    /// Sends queued payloads with `send` in order. A client whose payload the transport refuses
    /// gets nothing more this call and keeps its queue in order, also when it is not connected
    /// (the queue holds at most [`ReliableConfig::max_unacked`] messages and goes with
    /// [`Self::remove_peer`]); other clients go on. Returns the number sent.
    ///
    /// The channel must carry [`ReliableConfig::max_message_bytes`] and 9 bytes inside the game's
    /// message type. A payload it can never carry stays at the front of its client's queue, with
    /// one warning in the log: dropping it would lose a message without a report.
    pub fn flush(&mut self, mut send: impl FnMut(PeerId, &[u8]) -> Result<(), SendError>) -> usize {
        let mut sent = 0;
        let mut blocked: BTreeSet<PeerId> = BTreeSet::new();
        let mut kept = VecDeque::new();
        let acks = std::mem::take(&mut self.acks_owed);
        let acks = acks.into_iter().filter_map(|peer| {
            let through = self.peers.get(&peer)?.acked_to_peer;
            Some((peer, encode_ack(through)))
        });
        let queued = std::mem::take(&mut self.out);
        for (peer, bytes) in queued.into_iter().chain(acks) {
            let refused = if blocked.contains(&peer) {
                None
            } else {
                match send(peer, &bytes) {
                    Ok(()) => {
                        sent += 1;
                        continue;
                    }
                    Err(e) => Some(e),
                }
            };
            if let Some(e) = refused {
                warn_unsendable(&mut self.unsendable_told, &e);
                blocked.insert(peer);
            }
            if bytes.first() == Some(&KIND_ACK) {
                self.acks_owed.insert(peer);
            } else {
                kept.push_back((peer, bytes));
            }
        }
        self.out = kept;
        sent
    }

    /// The next message a client sent, in its order, each exactly once. Taking it marks it
    /// applied: the game applies it to the world in the tick it is stepping (or the next), so
    /// the journal carries it with that tick.
    pub fn poll_message(&mut self) -> Option<(PeerId, Vec<u8>)> {
        let (peer, seq, body) = self.delivered.pop_front()?;
        if let Some(p) = self.peers.get_mut(&peer)
            && seq > p.ledger.applied
        {
            p.ledger.applied = seq;
            self.changed.insert(peer);
        }
        Some((peer, body))
    }

    /// The next event.
    pub fn poll_event(&mut self) -> Option<ReliableEvent> {
        self.events.pop_front()
    }

    /// The counters.
    pub fn counters(&self) -> ReliableCounters {
        self.counters
    }

    /// Publishes the counters under `label` as the `reliable` object of `net.migration`: use the
    /// label this side's journal and hand-off publish under.
    pub fn publish(&self, label: &str, state: &mut NetAgentState) {
        state.publish_reliable(label, self.counters);
    }
}

/// Logs once that the channel can never carry a reliable payload: nothing a retry fixes.
pub(super) fn warn_unsendable(told: &mut bool, error: &SendError) {
    if !*told
        && matches!(
            error,
            SendError::TooLarge { .. } | SendError::UnknownStream(_) | SendError::Encode(_)
        )
    {
        *told = true;
        tracing::warn!(%error, "migration payload not sendable on its channel");
    }
}

fn push_range(ranges: &mut Vec<(u64, u64)>, first: u64, last: u64) {
    if first > last {
        return;
    }
    if let Some(prev) = ranges.last_mut()
        && prev.1 + 1 == first
    {
        prev.1 = last;
        return;
    }
    ranges.push((first, last));
}

/// The client's side of the reliable layer: one per client, kept across resumes.
#[derive(Debug)]
pub struct ReliableClient {
    config: ReliableConfig,
    next_seq: u64,
    /// Sent and not yet acknowledged, ascending.
    outbox: VecDeque<(u64, Vec<u8>)>,
    /// Index in `outbox` of the next message to hand out.
    cursor: usize,
    received: u64,
    ahead: BTreeMap<u64, Vec<u8>>,
    /// Host-to-client numbers a verdict reported lost, skipped by the receiver.
    skip: Vec<(u64, u64)>,
    control: VecDeque<Vec<u8>>,
    ack_owed: bool,
    host_lost: bool,
    /// `(received, sent, first_kept)` of the resume sent, until its verdict arrives.
    resume: Option<(u64, u64, u64)>,
    delivered: VecDeque<Vec<u8>>,
    events: VecDeque<ReliableEvent>,
    counters: ReliableCounters,
}

impl ReliableClient {
    /// A client with fresh streams.
    /// The configuration is [`ReliableConfig::sanitized`] first.
    pub fn new(config: ReliableConfig) -> Self {
        Self {
            config: config.sanitized(),
            next_seq: 0,
            outbox: VecDeque::new(),
            cursor: 0,
            received: 0,
            ahead: BTreeMap::new(),
            skip: Vec::new(),
            control: VecDeque::new(),
            ack_owed: false,
            host_lost: false,
            resume: None,
            delivered: VecDeque::new(),
            events: VecDeque::new(),
            counters: ReliableCounters::default(),
        }
    }

    /// Numbers `bytes` and keeps it until the host acknowledges it durably. Refused when too
    /// large or when [`ReliableConfig::max_unacked`] messages are kept. While the host is lost
    /// it is kept and goes to the host the client resumes to.
    pub fn send(&mut self, bytes: &[u8]) -> Result<u64, ReliableError> {
        if bytes.len() > self.config.max_message_bytes {
            return Err(ReliableError::TooLarge {
                len: bytes.len(),
                max: self.config.max_message_bytes,
            });
        }
        if self.outbox.len() >= self.config.max_unacked {
            return Err(ReliableError::Full(self.outbox.len()));
        }
        self.next_seq += 1;
        self.outbox.push_back((self.next_seq, bytes.to_vec()));
        self.counters.sent += 1;
        Ok(self.next_seq)
    }

    /// Messages kept for the host (sent or not, unacknowledged).
    pub fn kept(&self) -> usize {
        self.outbox.len()
    }

    /// Whether every kept message has been handed out and nothing else waits.
    pub fn caught_up(&self) -> bool {
        !self.host_lost && self.cursor >= self.outbox.len() && self.control.is_empty() && !self.ack_owed
    }

    /// Whether a resume was sent and its verdict has not arrived.
    pub fn awaiting_verdict(&self) -> bool {
        self.resume.is_some()
    }

    /// The host is lost: hand nothing out until [`Self::resumed`]. Kept messages stay kept.
    pub fn host_lost(&mut self) {
        self.host_lost = true;
        self.control.clear();
        self.ack_owed = false;
    }

    /// Whether the host is lost and the client has not resumed yet.
    pub fn is_host_lost(&self) -> bool {
        self.host_lost
    }

    /// The client is connected to its new host (a promoted successor, or this client's own
    /// promoted server). The next payloads are the resume and then every kept message again.
    pub fn resumed(&mut self) {
        self.host_lost = false;
        self.control.clear();
        // Both name numbers of the old host's stream past `received`, which the new host gives
        // out again.
        self.ahead.clear();
        self.skip.clear();
        self.ack_owed = false;
        let first_kept = self.outbox.front().map_or(self.next_seq + 1, |(s, _)| *s);
        let resume = (self.received, self.next_seq, first_kept);
        self.control
            .push_back(encode_resume(resume.0, resume.1, resume.2));
        self.resume = Some(resume);
        self.counters.redelivered += self.outbox.len() as u64;
        self.cursor = 0;
    }

    /// The next payload to send to the host on a reliable ordered channel, or `None` while the
    /// host is lost or nothing waits.
    pub fn poll_out(&mut self) -> Option<Vec<u8>> {
        if self.host_lost {
            return None;
        }
        if let Some(c) = self.control.pop_front() {
            return Some(c);
        }
        if self.ack_owed {
            self.ack_owed = false;
            return Some(encode_ack(self.received));
        }
        let (seq, body) = self.outbox.get(self.cursor)?;
        self.cursor += 1;
        Some(encode_data(*seq, body))
    }

    /// Takes one reliable-layer payload from the host.
    pub fn on_payload(&mut self, bytes: &[u8]) -> Result<(), ReliableError> {
        let result = self.take(bytes);
        if result.is_err() {
            self.counters.refused += 1;
        }
        result
    }

    fn take(&mut self, bytes: &[u8]) -> Result<(), ReliableError> {
        match decode(bytes)? {
            // The new host's verdict goes first on its ordered channel: before it, only the old
            // host can have sent this, about numbers the new host gives out again.
            Msg::Data { .. } | Msg::Ack { .. } if self.resume.is_some() => Err(ReliableError::Unexpected),
            Msg::Data { seq, body } => self.take_data(seq, body),
            Msg::Ack { through } => {
                self.prune(through);
                Ok(())
            }
            Msg::Verdict { applied, sent, lost } => self.take_verdict(applied, sent, &lost),
            Msg::Resume { .. } => Err(ReliableError::Unexpected),
        }
    }

    fn prune(&mut self, through: u64) {
        while self.outbox.front().is_some_and(|(s, _)| *s <= through) {
            self.outbox.pop_front();
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn skipped(&self, seq: u64) -> Option<u64> {
        self.skip
            .iter()
            .find(|(f, l)| *f <= seq && seq <= *l)
            .map(|(_, l)| *l)
    }

    fn advance(&mut self) {
        loop {
            let next = self.received + 1;
            if let Some(last) = self.skipped(next) {
                self.received = last;
                continue;
            }
            match self.ahead.remove(&next) {
                Some(body) => {
                    self.received = next;
                    self.delivered.push_back(body);
                    self.counters.delivered += 1;
                }
                None => break,
            }
        }
        self.skip.retain(|(_, l)| *l > self.received);
    }

    fn take_data(&mut self, seq: u64, body: &[u8]) -> Result<(), ReliableError> {
        let expected = self.received + 1;
        if seq < expected || self.skipped(seq).is_some() {
            self.counters.duplicates += 1;
            self.ack_owed = true;
            return Ok(());
        }
        if seq - expected > self.config.max_unacked as u64 {
            return Err(ReliableError::Gap { seq, expected });
        }
        self.ahead.entry(seq).or_insert_with(|| body.to_vec());
        self.advance();
        self.ack_owed = true;
        Ok(())
    }

    fn take_verdict(
        &mut self,
        applied: u64,
        host_sent: u64,
        lost: &[(u64, u64)],
    ) -> Result<(), ReliableError> {
        let Some((received, sent, first_kept)) = self.resume else {
            return Err(ReliableError::Unexpected);
        };
        if applied > sent {
            return Err(ReliableError::Mismatch { applied, sent });
        }
        self.resume = None;
        if first_kept > applied + 1 {
            let last = first_kept - 1;
            self.events.push_back(ReliableEvent::Lost {
                peer: None,
                direction: Direction::ToHost,
                first: applied + 1,
                last,
            });
            self.counters.lost = self.counters.lost.saturating_add(last - applied);
        }
        if received > host_sent {
            self.events.push_back(ReliableEvent::Rewound {
                peer: None,
                first: host_sent + 1,
                last: received,
            });
            self.counters.rewound = self.counters.rewound.saturating_add(received - host_sent);
        }
        let mut redelivered = host_sent.saturating_sub(received);
        for (first, last) in lost {
            if *last <= received {
                continue;
            }
            // What the client already has is not lost, whatever the host says.
            let first = (*first).max(received + 1);
            self.events.push_back(ReliableEvent::Lost {
                peer: None,
                direction: Direction::ToClient,
                first,
                last: *last,
            });
            let n = last - first + 1;
            self.counters.lost = self.counters.lost.saturating_add(n);
            redelivered = redelivered.saturating_sub(n);
            self.skip.push((first, *last));
        }
        self.prune(applied);
        self.advance();
        self.counters.resumes += 1;
        self.events.push_back(ReliableEvent::Resumed {
            peer: None,
            redelivered,
        });
        Ok(())
    }

    /// The next message from the host, in order, each exactly once.
    pub fn poll_message(&mut self) -> Option<Vec<u8>> {
        self.delivered.pop_front()
    }

    /// The next event.
    pub fn poll_event(&mut self) -> Option<ReliableEvent> {
        self.events.pop_front()
    }

    /// The counters.
    pub fn counters(&self) -> ReliableCounters {
        self.counters
    }

    /// Publishes the counters under `label` as the `reliable` object of `net.migration`: use the
    /// label this side's journal and hand-off publish under.
    pub fn publish(&self, label: &str, state: &mut NetAgentState) {
        state.publish_reliable(label, self.counters);
    }
}

/// A successor's shadow world with the host's [`DeliveryLedger`] beside it: it takes the ledger
/// off the journal's full states and events blobs ([`ReliableHost::journal_full`],
/// [`ReliableHost::journal_events`]) and hands the rest to the game's world, so the ledger is
/// always the one the world's tick holds.
#[derive(Debug)]
pub struct DeliveryShadow<W> {
    inner: W,
    ledger: DeliveryLedger,
}

impl<W> DeliveryShadow<W> {
    /// Wraps the game's shadow world.
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            ledger: DeliveryLedger::default(),
        }
    }

    /// The game's world.
    pub fn inner(&self) -> &W {
        &self.inner
    }

    /// The ledger as of the world's newest applied tick.
    pub fn ledger(&self) -> &DeliveryLedger {
        &self.ledger
    }

    /// The game's world and the ledger, for a promotion
    /// ([`ReliableHost::promoted`]).
    pub fn into_parts(self) -> (W, DeliveryLedger) {
        (self.inner, self.ledger)
    }
}

/// Splits a full state journaled with [`ReliableHost::journal_full`] into the ledger and the
/// game's bytes.
pub fn split_journal_full(bytes: &[u8]) -> Result<(DeliveryLedger, &[u8]), ReliableError> {
    let (len, rest) = split_len(bytes)?;
    let (ledger, game) = rest.split_at(len);
    Ok((DeliveryLedger::decode(ledger)?, game))
}

/// Splits an events blob journaled with [`ReliableHost::journal_events`] into the ledger delta
/// (when the tick carried one; apply it with [`DeliveryLedger::apply_delta`]) and the game's
/// events.
pub fn split_journal_events(bytes: &[u8]) -> Result<(Option<&[u8]>, &[u8]), ReliableError> {
    match bytes.split_first() {
        Some((&EVENTS_NO_LEDGER, game)) => Ok((None, game)),
        Some((&EVENTS_LEDGER_DELTA, rest)) => {
            let (len, rest) = split_len(rest)?;
            let (delta, game) = rest.split_at(len);
            Ok((Some(delta), game))
        }
        Some(_) => Err(WireError::Invalid("journaled events flag").into()),
        None => Err(WireError::Truncated { at: 0, needed: 1 }.into()),
    }
}

fn split_len(bytes: &[u8]) -> Result<(usize, &[u8]), ReliableError> {
    let Some((len, rest)) = bytes.split_first_chunk::<4>() else {
        return Err(WireError::Truncated {
            at: 0,
            needed: 4 - bytes.len(),
        }
        .into());
    };
    let len = u32::from_le_bytes(*len) as usize;
    if len > MAX_LEDGER_BYTES {
        return Err(WireError::TooLong {
            len,
            max: MAX_LEDGER_BYTES,
        }
        .into());
    }
    if len > rest.len() {
        return Err(WireError::Truncated {
            at: 4,
            needed: len - rest.len(),
        }
        .into());
    }
    Ok((len, rest))
}

impl<W: ShadowWorld> ShadowWorld for DeliveryShadow<W> {
    fn load_full(&mut self, tick: u64, bytes: &[u8]) -> Result<(), String> {
        let (ledger, game) = split_journal_full(bytes).map_err(|e| e.to_string())?;
        self.inner.load_full(tick, game)?;
        self.ledger = ledger;
        Ok(())
    }

    fn apply(&mut self, tick: u64, inputs: &[u8], events: &[u8]) -> Result<(), String> {
        let (delta, game) = split_journal_events(events).map_err(|e| e.to_string())?;
        let next = match delta {
            Some(delta) => {
                let mut next = self.ledger.clone();
                next.apply_delta(delta).map_err(|e| e.to_string())?;
                Some(next)
            }
            None => None,
        };
        self.inner.apply(tick, inputs, game)?;
        if let Some(next) = next {
            self.ledger = next;
        }
        Ok(())
    }

    fn digest(&self) -> WorldDigest {
        self.inner.digest()
    }
}

enum Msg<'a> {
    Data {
        seq: u64,
        body: &'a [u8],
    },
    Ack {
        through: u64,
    },
    Resume {
        received: u64,
        sent: u64,
        first_kept: u64,
    },
    Verdict {
        applied: u64,
        sent: u64,
        lost: Vec<(u64, u64)>,
    },
}

fn encode_data(seq: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8 + body.len());
    out.push(KIND_DATA);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn encode_ack(through: u64) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(9);
    w.u8(KIND_ACK);
    w.u64(through);
    w.finish()
}

fn encode_resume(received: u64, sent: u64, first_kept: u64) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(25);
    w.u8(KIND_RESUME);
    w.u64(received);
    w.u64(sent);
    w.u64(first_kept);
    w.finish()
}

fn encode_verdict(applied: u64, sent: u64, lost: &[(u64, u64)]) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(18 + lost.len() * 16);
    w.u8(KIND_VERDICT);
    w.u64(applied);
    w.u64(sent);
    let n = lost.len().min(VERDICT_RANGES_CAP);
    w.u8(n as u8);
    for (first, last) in lost.iter().take(n) {
        w.u64(*first);
        w.u64(*last);
    }
    w.finish()
}

/// Reads a message number, 0 for none.
fn read_seq(r: &mut WireReader<'_>) -> Result<u64, WireError> {
    let seq = r.u64()?;
    if seq > MAX_WIRE_SEQ {
        return Err(WireError::Invalid("reliable message number"));
    }
    Ok(seq)
}

/// Magic of the fuzz target's input: a run of reliable-layer chunks.
const FUZZ_MAGIC: [u8; 4] = *b"RGRH";
/// Most chunks in one fuzz input.
const FUZZ_MAX_CHUNKS: u8 = 64;

/// The fuzz entry of the reliable layer's decoders (fuzz target `net.reliable_handoff`,
/// ADR-16229). The input is `RGRH | chunk count u8 (1..=64)` and that many chunks, `selector u8 |
/// length u16 (little-endian) | bytes`: selector 0 is one payload of wire kinds 0x4B to 0x4E, 1 a
/// [`DeliveryLedger`]. Each chunk is decoded and encoded again into the same framing (what decodes
/// must round-trip). Untrusted bytes: an error, never a panic.
pub fn fuzz_reliable(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (magic, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or("input shorter than its magic")?;
    if *magic != FUZZ_MAGIC {
        return Err("not a run of reliable-layer chunks (magic)".into());
    }
    let (&count, mut rest) = rest.split_first().ok_or("chunk count cut")?;
    if count == 0 || count > FUZZ_MAX_CHUNKS {
        return Err(format!("chunk count {count}"));
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&FUZZ_MAGIC);
    out.push(count);
    for _ in 0..count {
        let (&selector, tail) = rest.split_first().ok_or("chunk cut")?;
        let (len, tail) = tail.split_first_chunk::<2>().ok_or("chunk length cut")?;
        let (body, tail) = tail
            .split_at_checked(usize::from(u16::from_le_bytes(*len)))
            .ok_or("chunk past the input")?;
        let again = match selector {
            0 => reencode(body).map_err(|e| e.to_string())?,
            1 => DeliveryLedger::decode(body)
                .and_then(|l| l.encode())
                .map_err(|e| e.to_string())?,
            other => return Err(format!("selector {other}")),
        };
        put_fuzz_chunk(&mut out, selector, &again);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err("bytes after the last chunk".into());
    }
    Ok(out)
}

/// The fuzz fixture of `net.reliable_handoff`: one payload of every wire kind and a ledger of two
/// players, one of them with retained messages, encoded by this module's own encoders.
pub fn fuzz_reliable_fixture() -> Vec<u8> {
    let ledger = DeliveryLedger {
        peers: BTreeMap::from([
            (
                PeerId(1),
                PeerLedger {
                    applied: 12,
                    sent: 9,
                    acked: 6,
                    retained: vec![(7, b"seven".to_vec()), (9, Vec::new())],
                },
            ),
            (PeerId(2), PeerLedger::default()),
        ]),
    };
    let payloads = [
        encode_data(7, b"unit 12 attacks"),
        encode_ack(41),
        encode_resume(6, 14, 11),
        encode_verdict(12, 9, &[(7, 7), (9, 9)]),
    ];
    let mut out = FUZZ_MAGIC.to_vec();
    out.push(payloads.len() as u8 + 1);
    for payload in &payloads {
        put_fuzz_chunk(&mut out, 0, payload);
    }
    put_fuzz_chunk(&mut out, 1, &ledger.encode().unwrap_or_default());
    out
}

/// Appends `selector u8 | length u16 | bytes`.
fn put_fuzz_chunk(out: &mut Vec<u8>, selector: u8, bytes: &[u8]) {
    let len = bytes.len().min(usize::from(u16::MAX)) as u16;
    out.push(selector);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&bytes[..usize::from(len)]);
}

/// Decodes one payload and encodes it again.
fn reencode(bytes: &[u8]) -> Result<Vec<u8>, ReliableError> {
    Ok(match decode(bytes)? {
        Msg::Data { seq, body } => encode_data(seq, body),
        Msg::Ack { through } => encode_ack(through),
        Msg::Resume {
            received,
            sent,
            first_kept,
        } => encode_resume(received, sent, first_kept),
        Msg::Verdict { applied, sent, lost } => encode_verdict(applied, sent, &lost),
    })
}

fn decode(bytes: &[u8]) -> Result<Msg<'_>, ReliableError> {
    let Some((&kind, rest)) = bytes.split_first() else {
        return Err(WireError::Truncated { at: 0, needed: 1 }.into());
    };
    if kind == KIND_DATA {
        let Some((seq, body)) = rest.split_first_chunk::<8>() else {
            return Err(WireError::Truncated {
                at: 1,
                needed: 8 - rest.len(),
            }
            .into());
        };
        let seq = u64::from_le_bytes(*seq);
        if seq == 0 || seq > MAX_WIRE_SEQ {
            return Err(WireError::Invalid("reliable message number").into());
        }
        if body.len() > MAX_RELIABLE_MESSAGE_BYTES {
            return Err(WireError::TooLong {
                len: body.len(),
                max: MAX_RELIABLE_MESSAGE_BYTES,
            }
            .into());
        }
        return Ok(Msg::Data { seq, body });
    }
    let mut r = WireReader::new(rest);
    let msg = match kind {
        KIND_ACK => Msg::Ack {
            through: read_seq(&mut r)?,
        },
        KIND_RESUME => {
            let received = read_seq(&mut r)?;
            let sent = read_seq(&mut r)?;
            let first_kept = r.u64()?;
            // Nothing kept is the number after the newest sent.
            if first_kept == 0 || first_kept > sent + 1 {
                return Err(WireError::Invalid("reliable resume first kept").into());
            }
            Msg::Resume {
                received,
                sent,
                first_kept,
            }
        }
        KIND_VERDICT => {
            let applied = read_seq(&mut r)?;
            let sent = read_seq(&mut r)?;
            let n = usize::from(r.u8()?);
            if n > VERDICT_RANGES_CAP {
                return Err(WireError::TooLong {
                    len: n,
                    max: VERDICT_RANGES_CAP,
                }
                .into());
            }
            let mut lost = Vec::with_capacity(n);
            let mut before = 0;
            for _ in 0..n {
                let first = r.u64()?;
                let last = r.u64()?;
                if first <= before || first > last || last > sent {
                    return Err(WireError::Invalid("reliable verdict range").into());
                }
                before = last;
                lost.push((first, last));
            }
            Msg::Verdict { applied, sent, lost }
        }
        _ => return Err(WireError::Invalid("reliable payload kind").into()),
    };
    r.finish()?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deltas that each retain more messages and acknowledge none add up in the successor. The
    /// ledger they make is held to the size one full ledger may have.
    #[test]
    fn deltas_cannot_grow_a_ledger_past_what_a_full_one_holds() {
        const BODY: usize = 1_000;
        let delta = |first: u64| {
            let mut w = WireWriter::new();
            w.u8(LEDGER_VERSION);
            w.u16(0);
            w.u16(1);
            w.u32(1);
            w.u64(0);
            w.u64(first + 9);
            w.u64(0);
            w.u16(10);
            for seq in first..first + 10 {
                w.u64(seq);
                w.bytes_u16(&[7; BODY], MAX_RELIABLE_MESSAGE_BYTES).expect("body");
            }
            w.finish()
        };
        let mut ledger = DeliveryLedger::new();
        ledger.apply_delta(&delta(1)).expect("fits");
        let before = ledger.clone();
        assert!(matches!(
            ledger.apply_delta(&delta(11)),
            Err(WireError::TooLong { len, max: MAX_LEDGER_BYTES }) if len > MAX_LEDGER_BYTES
        ));
        assert_eq!(ledger, before, "refused whole");
        assert!(ledger.encode().is_ok(), "what is held still encodes");
    }
}
