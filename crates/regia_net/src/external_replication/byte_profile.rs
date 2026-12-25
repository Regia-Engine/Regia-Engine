// SPDX-License-Identifier: MPL-2.0
//! Per-field, per-class and per-record-kind byte account of the ECS-free replication path
//! (spec 120 addendum A2).
//!
//! The profile is off until [`ExternalReplication::set_byte_profile`] is given a window. While it
//! is off, a send tick does not touch these buffers. While it is on, each send tick overwrites one
//! preallocated bucket: field bits are the writer's own lengths (value bits plus that field's
//! change bit, before any later coding), and record-header bits are measured before the first
//! field bit. Estimated bytes split the packet's bytes by those bit shares so the field rows plus
//! the header remainder equal the packet.

use std::collections::BTreeMap;

use super::{Client, ExternalError, ExternalKey, ExternalReplication, NetExternalStats, Row};
use crate::model::PeerId;
use crate::snapshot_delta::{ChargedSnapshotRecord, SnapshotRecordKind};

/// Send ticks kept when a caller turns the profile on without naming a window.
pub const DEFAULT_BYTE_PROFILE_WINDOW: u32 = 300;

/// Longest window [`ExternalReplication::set_byte_profile`] accepts.
pub const MAX_BYTE_PROFILE_WINDOW: u32 = 3600;

/// `add`, `update`, `remove`, then the overlapping `far` and `forced` counters.
const KIND_SLOTS: usize = 5;
const KIND_ADD: usize = 0;
const KIND_UPDATE: usize = 1;
const KIND_REMOVE: usize = 2;
const KIND_FAR: usize = 3;
const KIND_FORCED: usize = 4;

const KIND_NAMES: [&str; KIND_SLOTS] = ["add", "update", "remove", "far", "forced"];

/// Per-packet bit account collected on a client during `encode_client` when profiling is on.
#[derive(Debug, Default)]
pub(super) struct ClientPacketCharge {
    pub(super) packet_bytes: u32,
    pub(super) records: Vec<ChargedSnapshotRecord>,
    pub(super) field_bits: Vec<u64>,
    pub(super) field_records: Vec<u64>,
    pub(super) header_bits: u64,
    pub(super) included_bits: u64,
}

impl ClientPacketCharge {
    /// Zeroes the account for a schema of `fields` fields. The vectors keep their capacity.
    pub(super) fn reset(&mut self, fields: usize) {
        self.packet_bytes = 0;
        self.records.clear();
        self.field_bits.clear();
        self.field_bits.resize(fields, 0);
        self.field_records.clear();
        self.field_records.resize(fields, 0);
        self.header_bits = 0;
        self.included_bits = 0;
    }
}

/// Which rows a byte-profile query returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalByteBy {
    /// One row per schema field, in schema order.
    Field,
    /// One row per class index, then `unknown` when a record had no class.
    Class,
    /// `add`, `update`, `remove`, then the overlapping `far` and `forced` rows.
    Kind,
}

impl ExternalByteBy {
    /// The name the agent parameter `by` uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Field => "field",
            Self::Class => "class",
            Self::Kind => "kind",
        }
    }

    /// Parses [`Self::as_str`]. Anything else is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "field" => Some(Self::Field),
            "class" => Some(Self::Class),
            "kind" => Some(Self::Kind),
            _ => None,
        }
    }
}

/// One row of a byte profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalByteRow {
    /// Field name, class index (`unknown` when the class was lost), or record kind.
    pub key: String,
    /// Bits charged to this row over the window.
    pub bits: u64,
    /// This row's share of the profiled packet bytes, summed per packet.
    pub est_bytes: u64,
    /// Records that charged the row any bits (kinds and classes: records of that kind or class).
    pub records: u64,
    /// `bits` divided by the view's denominator. Zero when the denominator is zero.
    pub share: f64,
}

/// One peer's byte profile over a window of send ticks.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalByteView {
    /// Which rows [`ExternalByteView::rows`] holds.
    pub by: ExternalByteBy,
    /// Send ticks summed (the profile window when the caller omitted one).
    pub window_ticks: u32,
    /// The client.
    pub peer: u32,
    /// Rows in schema, class, or kind order. The editor sorts them.
    pub rows: Vec<ExternalByteRow>,
    /// Packet bytes in the window.
    pub packet_bytes: u64,
    /// Bytes in the window that are not a field's estimated share (headers, record headers, padding).
    pub header_bytes: u64,
    /// Sum of the included records' writer lengths in the window.
    pub pre_entropy_bits: u64,
    /// Kind-tag and id bits of the included records in the window.
    pub record_header_bits: u64,
    /// Packet bytes since the profile was turned on for this client. Does not roll off.
    pub lifetime_packet_bytes: u64,
    /// Header remainder since the profile was turned on.
    pub lifetime_header_bytes: u64,
    /// Field estimated bytes since the profile was turned on.
    pub lifetime_field_est_bytes: u64,
}

/// The newest profiled packet's bit account. Field bits plus record-header bits equal
/// [`ExternalPacketAccount::pre_entropy_bits`] when every field write was charged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalPacketAccount {
    /// The packet's length in bytes.
    pub packet_bytes: u32,
    /// Bytes that are not a field's estimated share.
    pub header_bytes: u32,
    /// Sum of the included records' writer lengths.
    pub pre_entropy_bits: u64,
    /// Kind-tag and id bits, measured before the field bits.
    pub record_header_bits: u64,
    /// One slot per schema field: value bits plus that field's change bit.
    pub field_bits: Vec<u64>,
    /// Per-field estimated bytes of this packet. They plus `header_bytes` equal `packet_bytes`.
    pub field_est_bytes: Vec<u32>,
}

/// Why a byte-profile query failed. [`ExternalProfileError::code`] is the agent code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalProfileError {
    /// The profile switch is off, or this label has no profile snapshot.
    ProfileOff,
    /// No snapshot was published under that label.
    LabelUnknown,
    /// That peer is not one of the published clients.
    PeerUnknown,
    /// The window is outside `1..=3600`, or longer than the profile's window.
    WindowOutOfRange,
}

impl ExternalProfileError {
    /// The stable lowercase code.
    pub fn code(self) -> &'static str {
        match self {
            Self::ProfileOff => "profile_off",
            Self::LabelUnknown => "label_unknown",
            Self::PeerUnknown => "peer_unknown",
            Self::WindowOutOfRange => "window_out_of_range",
        }
    }
}

/// One send tick. Vectors keep their length for the life of the ring so a later tick overwrites
/// them instead of allocating.
#[derive(Clone, Debug)]
struct TickBucket {
    occupied: bool,
    packet_bytes: u32,
    header_bytes: u32,
    record_header_bits: u64,
    pre_entropy_bits: u64,
    field_bits: Vec<u64>,
    field_records: Vec<u64>,
    field_est: Vec<u32>,
    kind_records: [u64; KIND_SLOTS],
    kind_bits: [u64; KIND_SLOTS],
    kind_est: [u32; KIND_SLOTS],
    class_records: Vec<u64>,
    class_bits: Vec<u64>,
    class_est: Vec<u32>,
}

impl TickBucket {
    fn blank(fields: usize, class_slots: usize) -> Self {
        Self {
            occupied: false,
            packet_bytes: 0,
            header_bytes: 0,
            record_header_bits: 0,
            pre_entropy_bits: 0,
            field_bits: vec![0; fields],
            field_records: vec![0; fields],
            field_est: vec![0; fields],
            kind_records: [0; KIND_SLOTS],
            kind_bits: [0; KIND_SLOTS],
            kind_est: [0; KIND_SLOTS],
            class_records: vec![0; class_slots],
            class_bits: vec![0; class_slots],
            class_est: vec![0; class_slots],
        }
    }

    fn reset(&mut self) {
        self.occupied = false;
        self.packet_bytes = 0;
        self.header_bytes = 0;
        self.record_header_bits = 0;
        self.pre_entropy_bits = 0;
        self.field_bits.fill(0);
        self.field_records.fill(0);
        self.field_est.fill(0);
        self.kind_records = [0; KIND_SLOTS];
        self.kind_bits = [0; KIND_SLOTS];
        self.kind_est = [0; KIND_SLOTS];
        self.class_records.fill(0);
        self.class_bits.fill(0);
        self.class_est.fill(0);
    }
}

/// One client's ring. Allocated when the profile turns on or the client is added, and dropped
/// when the profile turns off or the client leaves.
#[derive(Clone, Debug)]
pub(crate) struct ClientByteProfile {
    window: u32,
    /// Next write index.
    cursor: u32,
    filled: u32,
    ring: Vec<TickBucket>,
    lifetime_packet_bytes: u64,
    lifetime_header_bytes: u64,
    lifetime_field_est_bytes: u64,
}

impl ClientByteProfile {
    /// A ring of `window` empty ticks, with one slot per field and one extra class slot for
    /// records whose class index is no longer in the schema.
    pub(crate) fn new(window: u32, fields: usize, class_count: usize) -> Self {
        let window = window.max(1);
        let blank = TickBucket::blank(fields, class_count.saturating_add(1));
        let ring = vec![blank; window as usize];
        Self {
            window,
            cursor: 0,
            filled: 0,
            ring,
            lifetime_packet_bytes: 0,
            lifetime_header_bytes: 0,
            lifetime_field_est_bytes: 0,
        }
    }

    fn advance(&mut self) {
        self.cursor = self.cursor.wrapping_add(1) % self.window.max(1);
        if self.filled < self.window {
            self.filled += 1;
        }
    }

    /// Index of the occupied bucket `age` steps behind the newest (`0` is the newest).
    fn index_newest(&self, age: u32) -> usize {
        let window = self.window.max(1);
        let newest = self.cursor.wrapping_add(window).wrapping_sub(1) % window;
        (newest.wrapping_add(window).wrapping_sub(age) % window) as usize
    }

    /// Calls `f` on the newest occupied buckets, newest first, at most `n` of them.
    fn for_newest(&self, n: u32, mut f: impl FnMut(&TickBucket)) {
        let n = n.min(self.filled);
        for age in 0..n {
            if let Some(bucket) = self.ring.get(self.index_newest(age))
                && bucket.occupied
            {
                f(bucket);
            }
        }
    }

    /// Sums the newest `asked` ticks (the ring's own window when `asked` is `None`).
    pub(crate) fn view(
        &self,
        peer: u32,
        by: ExternalByteBy,
        asked: Option<u32>,
        field_names: &[String],
    ) -> Result<ExternalByteView, ExternalProfileError> {
        let window_ticks = check_window(self.window, asked)?;
        let mut field_bits = vec![0u64; field_names.len()];
        let mut field_records = vec![0u64; field_names.len()];
        let mut field_est = vec![0u64; field_names.len()];
        let mut kind_records = [0u64; KIND_SLOTS];
        let mut kind_bits = [0u64; KIND_SLOTS];
        let mut kind_est = [0u64; KIND_SLOTS];
        let class_slots = self.ring.first().map(|b| b.class_bits.len()).unwrap_or(0);
        let mut class_records = vec![0u64; class_slots];
        let mut class_bits = vec![0u64; class_slots];
        let mut class_est = vec![0u64; class_slots];
        let mut packet_bytes = 0u64;
        let mut header_bytes = 0u64;
        let mut pre_entropy_bits = 0u64;
        let mut record_header_bits = 0u64;
        self.for_newest(window_ticks, |bucket| {
            packet_bytes += u64::from(bucket.packet_bytes);
            header_bytes += u64::from(bucket.header_bytes);
            pre_entropy_bits += bucket.pre_entropy_bits;
            record_header_bits += bucket.record_header_bits;
            for (slot, bits) in field_bits.iter_mut().zip(&bucket.field_bits) {
                *slot += *bits;
            }
            for (slot, n) in field_records.iter_mut().zip(&bucket.field_records) {
                *slot += *n;
            }
            for (slot, n) in field_est.iter_mut().zip(&bucket.field_est) {
                *slot += u64::from(*n);
            }
            for (slot, n) in kind_records.iter_mut().zip(bucket.kind_records) {
                *slot += n;
            }
            for (slot, n) in kind_bits.iter_mut().zip(bucket.kind_bits) {
                *slot += n;
            }
            for (slot, n) in kind_est.iter_mut().zip(bucket.kind_est) {
                *slot += u64::from(n);
            }
            for (slot, n) in class_records.iter_mut().zip(&bucket.class_records) {
                *slot += *n;
            }
            for (slot, n) in class_bits.iter_mut().zip(&bucket.class_bits) {
                *slot += *n;
            }
            for (slot, n) in class_est.iter_mut().zip(&bucket.class_est) {
                *slot += u64::from(*n);
            }
        });
        let rows = match by {
            ExternalByteBy::Field => {
                let whole = field_bits.iter().sum();
                field_names
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        row(
                            name.clone(),
                            field_bits.get(i).copied().unwrap_or(0),
                            field_est.get(i).copied().unwrap_or(0),
                            field_records.get(i).copied().unwrap_or(0),
                            share(field_bits.get(i).copied().unwrap_or(0), whole),
                        )
                    })
                    .collect()
            }
            ExternalByteBy::Class => {
                let mut rows = Vec::with_capacity(class_slots);
                for (i, ((records, bits), est)) in
                    class_records.iter().zip(&class_bits).zip(&class_est).enumerate()
                {
                    let unknown = i + 1 == class_slots;
                    if unknown && *records == 0 && *bits == 0 {
                        continue;
                    }
                    let key = if unknown {
                        "unknown".to_owned()
                    } else {
                        i.to_string()
                    };
                    rows.push(row(key, *bits, *est, *records, share(*bits, pre_entropy_bits)));
                }
                rows
            }
            ExternalByteBy::Kind => KIND_NAMES
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    row(
                        (*name).to_owned(),
                        kind_bits[i],
                        kind_est[i],
                        kind_records[i],
                        share(kind_bits[i], pre_entropy_bits),
                    )
                })
                .collect(),
        };
        Ok(ExternalByteView {
            by,
            window_ticks,
            peer,
            rows,
            packet_bytes,
            header_bytes,
            pre_entropy_bits,
            record_header_bits,
            lifetime_packet_bytes: self.lifetime_packet_bytes,
            lifetime_header_bytes: self.lifetime_header_bytes,
            lifetime_field_est_bytes: self.lifetime_field_est_bytes,
        })
    }

    /// The newest occupied tick, for the per-packet bit-sum check.
    pub(crate) fn last_account(&self) -> Option<ExternalPacketAccount> {
        if self.filled == 0 {
            return None;
        }
        let bucket = self.ring.get(self.index_newest(0))?;
        if !bucket.occupied {
            return None;
        }
        Some(ExternalPacketAccount {
            packet_bytes: bucket.packet_bytes,
            header_bytes: bucket.header_bytes,
            pre_entropy_bits: bucket.pre_entropy_bits,
            record_header_bits: bucket.record_header_bits,
            field_bits: bucket.field_bits.clone(),
            field_est_bytes: bucket.field_est.clone(),
        })
    }
}

fn row(key: String, bits: u64, est_bytes: u64, records: u64, share: f64) -> ExternalByteRow {
    ExternalByteRow {
        key,
        bits,
        est_bytes,
        records,
        share,
    }
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

fn check_window(profile_window: u32, asked: Option<u32>) -> Result<u32, ExternalProfileError> {
    match asked {
        None => Ok(profile_window),
        Some(n) if (1..=MAX_BYTE_PROFILE_WINDOW).contains(&n) && n <= profile_window => Ok(n),
        Some(_) => Err(ExternalProfileError::WindowOutOfRange),
    }
}

/// Splits `packet_bytes` across `bits`. Returns the header remainder so the written estimates
/// plus that remainder equal `packet_bytes`.
fn fill_est(bits: &[u64], packet_bytes: u32, pre_entropy_bits: u64, out: &mut [u32]) -> u32 {
    out.fill(0);
    let n = bits.len().min(out.len());
    let packet = u64::from(packet_bytes);
    if packet == 0 || n == 0 {
        return 0;
    }
    let pkt_bits = packet.saturating_mul(8);
    let denom = if pre_entropy_bits > pkt_bits {
        pre_entropy_bits.max(1)
    } else {
        pkt_bits.max(1)
    };
    let mut sum = 0u64;
    for (slot, &part) in out[..n].iter_mut().zip(bits) {
        let est = part.saturating_mul(packet) / denom;
        let est = u32::try_from(est).unwrap_or(u32::MAX);
        *slot = est;
        sum = sum.saturating_add(u64::from(est));
    }
    if sum > packet {
        let mut over = sum - packet;
        for slot in out[..n].iter_mut().rev() {
            if over == 0 {
                break;
            }
            let have = u64::from(*slot);
            let take = have.min(over);
            *slot = u32::try_from(have - take).unwrap_or(0);
            over -= take;
        }
        sum = packet - over;
    }
    u32::try_from(packet.saturating_sub(sum)).unwrap_or(0)
}

fn est_one(bits: u64, packet_bytes: u32, pre_entropy_bits: u64) -> u32 {
    let mut out = [0u32; 1];
    let _header = fill_est(&[bits], packet_bytes, pre_entropy_bits, &mut out);
    out[0]
}

/// Measured charges of one encoded packet. The slices are this send's encoder scratch.
#[derive(Copy, Clone)]
struct PacketAccount<'a> {
    field_bits: &'a [u64],
    field_records: &'a [u64],
    record_header_bits: u64,
    pre_entropy_bits: u64,
    records: &'a [ChargedSnapshotRecord],
    class_of: &'a [(usize, bool)],
}

/// Writes one encoded packet into the next ring slot and adds it to the lifetime counters.
fn account_packet(profile: &mut ClientByteProfile, packet_bytes: u32, account: &PacketAccount<'_>) {
    let PacketAccount {
        field_bits,
        field_records,
        record_header_bits,
        pre_entropy_bits,
        records,
        class_of,
    } = *account;
    let Some(bucket) = profile.ring.get_mut(profile.cursor as usize) else {
        return;
    };
    bucket.reset();
    bucket.occupied = true;
    bucket.packet_bytes = packet_bytes;
    bucket.pre_entropy_bits = pre_entropy_bits;
    bucket.record_header_bits = record_header_bits;
    let n = bucket.field_bits.len().min(field_bits.len());
    bucket.field_bits[..n].copy_from_slice(&field_bits[..n]);
    let m = bucket.field_records.len().min(field_records.len());
    bucket.field_records[..m].copy_from_slice(&field_records[..m]);
    let header = fill_est(
        &bucket.field_bits,
        packet_bytes,
        pre_entropy_bits,
        &mut bucket.field_est,
    );
    bucket.header_bytes = header;
    for (rec, (class, far)) in records.iter().zip(class_of.iter().copied()) {
        let bits = u64::from(rec.total_bits);
        let primary = match rec.kind {
            SnapshotRecordKind::Add => KIND_ADD,
            SnapshotRecordKind::Remove => KIND_REMOVE,
            SnapshotRecordKind::Update | SnapshotRecordKind::Forced => KIND_UPDATE,
        };
        bucket.kind_records[primary] += 1;
        bucket.kind_bits[primary] += bits;
        if rec.kind == SnapshotRecordKind::Forced {
            bucket.kind_records[KIND_FORCED] += 1;
            bucket.kind_bits[KIND_FORCED] += bits;
        }
        if far && rec.kind != SnapshotRecordKind::Remove {
            bucket.kind_records[KIND_FAR] += 1;
            bucket.kind_bits[KIND_FAR] += bits;
        }
        if let Some(slot) = bucket.class_records.get_mut(class) {
            *slot += 1;
        }
        if let Some(slot) = bucket.class_bits.get_mut(class) {
            *slot += bits;
        }
    }
    let kind_bits = bucket.kind_bits;
    for (est, bits) in bucket.kind_est.iter_mut().zip(kind_bits) {
        *est = est_one(bits, packet_bytes, pre_entropy_bits);
    }
    for (est, &bits) in bucket.class_est.iter_mut().zip(bucket.class_bits.iter()) {
        *est = est_one(bits, packet_bytes, pre_entropy_bits);
    }
    let field_est_sum = bucket.field_est.iter().map(|n| u64::from(*n)).sum::<u64>();
    profile.lifetime_packet_bytes += u64::from(packet_bytes);
    profile.lifetime_header_bytes += u64::from(header);
    profile.lifetime_field_est_bytes += field_est_sum;
    profile.advance();
}

/// Occupies the next ring slot with zeros. A skipped send is a tick, and it adds no bytes.
pub(crate) fn account_skip(profile: &mut ClientByteProfile) {
    let Some(bucket) = profile.ring.get_mut(profile.cursor as usize) else {
        return;
    };
    bucket.reset();
    bucket.occupied = true;
    profile.advance();
}

/// A published copy of the live rings. Agents read this, not the replication value.
#[derive(Clone, Debug)]
pub(crate) struct PublishedByteProfile {
    window: u32,
    field_names: Vec<String>,
    peers: BTreeMap<PeerId, ClientByteProfile>,
}

impl PublishedByteProfile {
    fn query(
        &self,
        label_peers: &[u32],
        peer: Option<PeerId>,
        by: ExternalByteBy,
        window_ticks: Option<u32>,
    ) -> Result<Vec<ExternalByteView>, ExternalProfileError> {
        // Reject a bad window before the peer check, so every peer of this label agrees.
        let _ = check_window(self.window, window_ticks)?;
        if let Some(peer) = peer {
            if !label_peers.contains(&peer.0) {
                return Err(ExternalProfileError::PeerUnknown);
            }
            let view = match self.peers.get(&peer) {
                Some(profile) => profile.view(peer.0, by, window_ticks, &self.field_names)?,
                None => empty_view(peer.0, by, window_ticks.unwrap_or(self.window)),
            };
            return Ok(vec![view]);
        }
        let mut views = Vec::new();
        for (peer, profile) in &self.peers {
            views.push(profile.view(peer.0, by, window_ticks, &self.field_names)?);
        }
        Ok(views)
    }

    fn top_fields(&self, peer: PeerId) -> Vec<(String, u64)> {
        let Some(profile) = self.peers.get(&peer) else {
            return Vec::new();
        };
        let Ok(view) = profile.view(peer.0, ExternalByteBy::Field, None, &self.field_names) else {
            return Vec::new();
        };
        let mut rows: Vec<(String, u64)> = view
            .rows
            .into_iter()
            .filter(|row| row.est_bytes > 0)
            .map(|row| (row.key, row.est_bytes))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(3);
        rows
    }
}

fn empty_view(peer: u32, by: ExternalByteBy, window_ticks: u32) -> ExternalByteView {
    ExternalByteView {
        by,
        window_ticks,
        peer,
        rows: Vec::new(),
        packet_bytes: 0,
        header_bytes: 0,
        pre_entropy_bits: 0,
        record_header_bits: 0,
        lifetime_packet_bytes: 0,
        lifetime_header_bytes: 0,
        lifetime_field_est_bytes: 0,
    }
}

impl NetExternalStats {
    /// Stores a request for the game to apply with [`ExternalReplication::apply_byte_profile_request`].
    /// `None` asks for the profile to turn off. The caller has already checked the window.
    pub fn request_byte_profile(&mut self, label: &str, window: Option<u32>) {
        self.byte_profile_requests.insert(label.to_owned(), window);
    }

    /// Takes the pending request for `label`. `None` when nothing is pending. `Some(None)` turns
    /// the profile off. `Some(Some(n))` turns it on for `n` send ticks.
    pub fn take_byte_profile_request(&mut self, label: &str) -> Option<Option<u32>> {
        self.byte_profile_requests.remove(label)
    }

    /// Replaces `label`'s published profile. Called only after [`NetExternalStats::publish`] stored
    /// the stats, so a refused new label never keeps a profile.
    pub(crate) fn store_byte_profile(&mut self, label: &str, profile: PublishedByteProfile) {
        self.byte_profiles.insert(label.to_owned(), profile);
    }

    /// Drops `label`'s published profile. The stats entry stays.
    pub(crate) fn clear_byte_profile(&mut self, label: &str) {
        self.byte_profiles.remove(label);
    }

    /// Whether `label` was published with [`NetExternalStats::publish`].
    pub fn has_label(&self, label: &str) -> bool {
        self.entries.contains_key(label)
    }

    /// The byte profile of one label, or of every label that has one.
    ///
    /// `peer` limits the answer to one client. `window_ticks` sums that many newest send ticks;
    /// omitted, it uses the profile's window. A label that was never published is
    /// [`ExternalProfileError::LabelUnknown`]. A published label with the switch off is
    /// [`ExternalProfileError::ProfileOff`].
    pub fn query_byte_profile(
        &self,
        label: Option<&str>,
        peer: Option<PeerId>,
        by: ExternalByteBy,
        window_ticks: Option<u32>,
    ) -> Result<Vec<(String, ExternalByteView)>, ExternalProfileError> {
        if let Some(label) = label {
            if !self.entries.contains_key(label) {
                return Err(ExternalProfileError::LabelUnknown);
            }
            let Some(profile) = self.byte_profiles.get(label) else {
                return Err(ExternalProfileError::ProfileOff);
            };
            let clients = self.entries.get(label).map(client_ids).unwrap_or_default();
            return Ok(profile
                .query(&clients, peer, by, window_ticks)?
                .into_iter()
                .map(|view| (label.to_owned(), view))
                .collect());
        }
        if self.byte_profiles.is_empty() {
            return Err(ExternalProfileError::ProfileOff);
        }
        // A window that does not fit every profile fails before any peer is judged.
        for profile in self.byte_profiles.values() {
            let _ = check_window(profile.window, window_ticks)?;
        }
        let mut out = Vec::new();
        if let Some(peer) = peer {
            let mut known = false;
            for (label, profile) in &self.byte_profiles {
                let clients = self.entries.get(label).map(client_ids).unwrap_or_default();
                if !clients.contains(&peer.0) {
                    continue;
                }
                known = true;
                for view in profile.query(&clients, Some(peer), by, window_ticks)? {
                    out.push((label.clone(), view));
                }
            }
            if !known {
                return Err(ExternalProfileError::PeerUnknown);
            }
            return Ok(out);
        }
        for (label, profile) in &self.byte_profiles {
            let clients = self.entries.get(label).map(client_ids).unwrap_or_default();
            for view in profile.query(&clients, None, by, window_ticks)? {
                out.push((label.clone(), view));
            }
        }
        Ok(out)
    }

    /// One overlay line per client that has field bytes: the three fields with the most estimated
    /// bytes. Empty when no profile is published or every field is zero.
    pub fn byte_profile_overlay_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (label, profile) in &self.byte_profiles {
            let mut peers: Vec<PeerId> = profile.peers.keys().copied().collect();
            peers.sort_unstable();
            for peer in peers {
                let top = profile.top_fields(peer);
                if top.is_empty() {
                    continue;
                }
                let body = top
                    .iter()
                    .map(|(name, bytes)| format!("{name} {bytes} B"))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("ext {label} p{}: {body}", peer.0));
            }
        }
        lines
    }
}

fn client_ids(entry: &super::ExternalStatsEntry) -> Vec<u32> {
    entry.stats.clients.iter().map(|c| c.peer).collect()
}

fn class_of_record<K: ExternalKey>(
    rows: &[Row],
    row_keys: &[K],
    client: &Client,
    id: crate::model::NetId,
    kind: SnapshotRecordKind,
    class_count: usize,
) -> (usize, bool) {
    use crate::interest::RateTier;
    let unknown = class_count;
    if kind == SnapshotRecordKind::Remove {
        let class = row_keys
            .iter()
            .position(|key| key.net_id() == id)
            .and_then(|slot| rows.get(slot))
            .map(|row| usize::from(row.class));
        return (class.filter(|c| *c < class_count).unwrap_or(unknown), false);
    }
    let Ok(at) = client.ids.binary_search_by_key(&id, |(net_id, _)| *net_id) else {
        return (unknown, false);
    };
    let Some(&(_, slot)) = client.ids.get(at) else {
        return (unknown, false);
    };
    let class = rows.get(slot as usize).map(|row| usize::from(row.class));
    let far = client
        .held
        .get(&slot)
        .is_some_and(|held| held.tier == RateTier::Far);
    (class.filter(|c| *c < class_count).unwrap_or(unknown), far)
}

impl<K: ExternalKey> ExternalReplication<K> {
    /// Turns the byte profile on for `window` send ticks, or off when `window` is `None`.
    ///
    /// `Some(0)` and any window above [`MAX_BYTE_PROFILE_WINDOW`] are
    /// [`ExternalError::InvalidConfig`]. The same window again keeps the rings. A different
    /// window drops them and allocates new ones. Off drops the rings and the per-packet scratch.
    pub fn set_byte_profile(&mut self, window: Option<u32>) -> Result<(), ExternalError> {
        match window {
            None => {
                self.byte_window = None;
                self.profiles.clear();
                self.charge_class = Vec::new();
                for (_, client) in &mut self.clients {
                    client.profile_packets = Vec::new();
                    client.profile_spare = Vec::new();
                    client.profile_skipped = false;
                }
                Ok(())
            }
            Some(n) if n == 0 || n > MAX_BYTE_PROFILE_WINDOW => Err(ExternalError::InvalidConfig {
                field: "byte_profile_window",
                message: format!("must be 1..={MAX_BYTE_PROFILE_WINDOW}, is {n}"),
            }),
            Some(n) if self.byte_window == Some(n) => Ok(()),
            Some(n) => {
                self.byte_window = Some(n);
                self.profiles.clear();
                let peers: Vec<PeerId> = self.clients().collect();
                let fields = self.schema.field_count();
                let classes = self.classes.len();
                for peer in peers {
                    self.profiles
                        .insert(peer, ClientByteProfile::new(n, fields, classes));
                }
                Ok(())
            }
        }
    }

    /// The window, when the profile is on.
    pub fn byte_profile_window(&self) -> Option<u32> {
        self.byte_window
    }

    /// The live profile of one client. [`ExternalProfileError::ProfileOff`] when the switch is off.
    pub fn byte_profile(
        &self,
        peer: PeerId,
        by: ExternalByteBy,
        window_ticks: Option<u32>,
    ) -> Result<ExternalByteView, ExternalProfileError> {
        let Some(window) = self.byte_window else {
            return Err(ExternalProfileError::ProfileOff);
        };
        if self.client_index(peer).is_err() {
            return Err(ExternalProfileError::PeerUnknown);
        }
        let names: Vec<String> = self
            .schema
            .fields()
            .iter()
            .map(|field| field.name.clone())
            .collect();
        match self.profiles.get(&peer) {
            Some(profile) => profile.view(peer.0, by, window_ticks, &names),
            None => Ok(empty_view(peer.0, by, check_window(window, window_ticks)?)),
        }
    }

    /// The newest profiled packet for `peer`, for the bit-sum check.
    pub fn last_packet_account(&self, peer: PeerId) -> Option<ExternalPacketAccount> {
        self.profiles.get(&peer)?.last_account()
    }

    /// Applies one pending [`NetExternalStats::request_byte_profile`] for `label`.
    ///
    /// `Ok(false)` when the agent has not asked. The game calls this beside
    /// [`ExternalReplication::publish_stats`]: the replication value is not in the world, so the
    /// agent can only leave the request here.
    pub fn apply_byte_profile_request(
        &mut self,
        label: &str,
        stats: &mut NetExternalStats,
    ) -> Result<bool, ExternalError> {
        let Some(window) = stats.take_byte_profile_request(label) else {
            return Ok(false);
        };
        self.set_byte_profile(window)?;
        Ok(true)
    }

    /// Allocates `peer`'s ring when the profile is already on. A no-op when it is off.
    pub(crate) fn open_profile(&mut self, peer: PeerId) {
        let Some(window) = self.byte_window else {
            return;
        };
        let fields = self.schema.field_count();
        let classes = self.classes.len();
        self.profiles
            .entry(peer)
            .or_insert_with(|| ClientByteProfile::new(window, fields, classes));
    }

    /// Drops `peer`'s ring. The client's counters stay until the caller removes the client.
    pub(crate) fn drop_profile(&mut self, peer: PeerId) {
        self.profiles.remove(&peer);
    }

    /// A copy of the live rings, or `None` when the profile is off.
    pub(crate) fn profile_snapshot(&self) -> Option<PublishedByteProfile> {
        let window = self.byte_window?;
        Some(PublishedByteProfile {
            window,
            field_names: self
                .schema
                .fields()
                .iter()
                .map(|field| field.name.clone())
                .collect(),
            peers: self.profiles.clone(),
        })
    }

    /// Counts a send tick that wrote no packet. Lifetime byte counters stay unchanged.
    pub(crate) fn note_budget_skip(&mut self, peer: PeerId) {
        if let Some(profile) = self.profiles.get_mut(&peer) {
            account_skip(profile);
        }
    }

    /// Charges each packet `client` encoded in this send tick to `peer`'s byte profile.
    pub(super) fn note_client_packets(&mut self, peer: PeerId, client: &mut Client) {
        if self.byte_window.is_none() {
            return;
        }
        let mut class_of = std::mem::take(&mut self.charge_class);
        let mut packets = std::mem::take(&mut client.profile_packets);
        let class_count = self.classes.len();
        for charge in &packets {
            class_of.clear();
            for rec in &charge.records {
                class_of.push(class_of_record(
                    &self.rows,
                    &self.row_keys,
                    client,
                    rec.id,
                    rec.kind,
                    class_count,
                ));
            }
            if let Some(profile) = self.profiles.get_mut(&peer) {
                account_packet(
                    profile,
                    charge.packet_bytes,
                    &PacketAccount {
                        field_bits: &charge.field_bits,
                        field_records: &charge.field_records,
                        record_header_bits: charge.header_bits,
                        pre_entropy_bits: charge.included_bits,
                        records: &charge.records,
                        class_of: &class_of,
                    },
                );
            }
        }
        client.profile_spare.append(&mut packets);
        client.profile_packets = packets;
        self.charge_class = class_of;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_estimates_plus_header_equal_the_packet() {
        let mut out = [0u32; 3];
        let header = fill_est(&[64, 1, 1], 20, 66, &mut out);
        assert_eq!(
            u64::from(out[0]) + u64::from(out[1]) + u64::from(out[2]) + u64::from(header),
            20
        );
        let header = fill_est(&[0, 0], 12, 0, &mut out);
        assert_eq!(header, 12);
        assert_eq!(out[0], 0);
        // More record bits than packet bits: each field takes its share of the packet.
        let header = fill_est(&[500, 500], 10, 1000, &mut out);
        assert_eq!(out[0], 5);
        assert_eq!(out[1], 5);
        assert_eq!(header, 0);
    }

    #[test]
    fn a_window_outside_the_profile_is_rejected() {
        assert_eq!(check_window(300, None), Ok(300));
        assert_eq!(check_window(300, Some(300)), Ok(300));
        assert_eq!(check_window(300, Some(1)), Ok(1));
        assert!(check_window(300, Some(0)).is_err());
        assert!(check_window(300, Some(301)).is_err());
        assert!(check_window(300, Some(3601)).is_err());
    }
}
