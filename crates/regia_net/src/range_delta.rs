// SPDX-License-Identifier: MPL-2.0
//! Keyed byte-range snapshots and their deltas, encoded for many recipients at once (ADR-16100,
//! `docs/formats/range-delta.md`).
//!
//! An app that composes its own state packets describes a snapshot as an ordered list of keyed byte
//! ranges: a [`RangeKey`] (an app-chosen `(kind, sub)` pair, ordered by `kind` and then `sub`) and the
//! range's bytes. [`RangeSnapshot`] holds one, refusing keys that are not strictly increasing, ranges
//! longer than a `u32` length and snapshots over the size cap with a typed [`RangeDeltaError`].
//!
//! A delta of `(base, target)` walks both snapshots by key: every range is kept, patched (byte edits),
//! replaced, dropped or inserted, and [`apply_range_delta`] turns the base and the delta back into the
//! target exactly. A full snapshot is a delta against no base.
//!
//! **Shared target, encoded once.** A send tick's canonical state is one [`RangeSnapshot`], built once:
//! pushing a range hashes it, so no recipient re-hashes or copies it. A recipient whose target is the
//! canonical state uses [`DeltaTarget::Shared`]; a recipient that sees a different view (private
//! ranges, hidden ranges) passes a [`RangeView`] holding only the ranges that differ, and the encoder
//! walks the canonical state and the view together without building the merged target. Two ranges are
//! compared by length and hash first and by bytes only when both match, so equal ranges cost one
//! comparison of their bytes and unequal ones usually none.
//!
//! **Batch.** [`RangeDeltaBatch`] encodes one delta per recipient as jobs on the
//! [`regia_core::tasks`] compute pool, keeps each recipient's output buffer between calls (no allocation
//! once the buffers have grown) and returns results by recipient index. Its bytes are the same for any
//! worker count, serial included: each delta depends only on its own inputs, there is no hash-map
//! iteration and no float.
//!
//! **Patch or replace.** A changed range is patched only when both its base and target lengths are at
//! most [`RangeDeltaConfig::patch_max_bytes`] and the patch is strictly smaller than the replacement
//! (an op byte, the length varint and the bytes); otherwise it is replaced. Equal lengths patch every
//! run of differing bytes, merging runs separated by at most [`PATCH_MERGE_GAP`] equal bytes (a gap
//! that short costs less than a new edit's header); different lengths patch the middle between the
//! common prefix and the common suffix. The rule is the sender's choice only: every edit is explicit
//! in the delta, so a receiver applies it without knowing the sender's configuration.

use std::cmp::Ordering;

/// The bytes every range delta starts with.
pub const RANGE_DELTA_MAGIC: [u8; 4] = *b"RGRD";

/// The range delta format version this build writes and reads.
pub const RANGE_DELTA_VERSION: u32 = 1;

/// Default cap on a snapshot's total range bytes (16 MiB).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 16 << 20;

/// Default cap on the base and target lengths of a range the encoder tries to patch (256 KiB).
pub const DEFAULT_PATCH_MAX_BYTES: usize = 256 << 10;

/// The longest run of equal bytes an equal-length patch absorbs into one edit rather than starting a
/// new edit (whose header costs at least three bytes).
pub const PATCH_MERGE_GAP: usize = 3;

/// The frozen wire layout of format version 1, as `cargo xtask check-formats` fingerprints it (format
/// `range-delta`). Never edit a line: add a format version instead.
pub const RANGE_DELTA_LAYOUT: &[&str] = &[
    "magic:RGRD;version:u32le=1;flags:u8=0;base_fingerprint:u64le;target_fingerprint:u64le;",
    "target_ranges:varint;target_bytes:varint;ops*;varint=LEB128 u64;",
    "1=keep[count:varint>0];2=drop[count:varint>0];",
    "3=insert[kind:varint(u32),sub:varint(u64),len:varint(u32),bytes];",
    "4=replace[len:varint(u32),bytes];",
    "5=patch[edits:varint,(skip:varint,delete:varint,insert:varint,bytes)*,rest copied];",
    "keep/drop/replace/patch consume base ranges in order;ops cover the whole base;",
    "fingerprint=fold(mix,(kind,sub,len,range_hash)*,count)",
];

const OP_KEEP: u8 = 1;
const OP_DROP: u8 = 2;
const OP_INSERT: u8 = 3;
const OP_REPLACE: u8 = 4;
const OP_PATCH: u8 = 5;

/// Fixed header bytes before the two varints: magic, version, flags and the two fingerprints.
const FIXED_HEADER_BYTES: usize = 4 + 4 + 1 + 8 + 8;

/// A range's key: an app-chosen kind and sub-id. Keys order by `kind`, then by `sub` (the derived
/// order follows the field order), and two ranges match when their keys are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RangeKey {
    /// The range's kind (for example a record type).
    pub kind: u32,
    /// The range's id within its kind (for example an entity id).
    pub sub: u64,
}

impl RangeKey {
    /// A key from its kind and sub-id.
    pub const fn new(kind: u32, sub: u64) -> Self {
        Self { kind, sub }
    }
}

/// Why a snapshot, view or delta was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RangeDeltaError {
    /// A key was not strictly after the key before it.
    #[error("range {index}: key {key:?} is not after the previous key {previous:?}")]
    KeyOrder {
        /// The refused range's index.
        index: usize,
        /// The key before it.
        previous: RangeKey,
        /// The refused key.
        key: RangeKey,
    },
    /// A range was longer than a `u32` length.
    #[error("a range of {len} bytes is longer than a u32 length")]
    RangeTooLong {
        /// The range's length.
        len: usize,
    },
    /// A snapshot's total range bytes would pass its cap.
    #[error("a snapshot of {bytes} bytes is over the {cap}-byte cap")]
    SnapshotTooLarge {
        /// The total the snapshot would reach.
        bytes: u64,
        /// The cap.
        cap: usize,
    },
    /// The bytes do not start with [`RANGE_DELTA_MAGIC`].
    #[error("not a range delta (bad magic)")]
    BadMagic,
    /// The delta's format version is not the one this build reads.
    #[error(
        "range delta version {got} is not readable by this build (it reads version {supported}); upgrade the engine"
    )]
    UnsupportedVersion {
        /// The delta's version.
        got: u32,
        /// The version this build reads.
        supported: u32,
    },
    /// The delta was encoded against a base other than the one it was applied to.
    #[error("the range delta was encoded against another base")]
    BaseMismatch,
    /// Applying the delta did not reproduce the target it was encoded for.
    #[error("the applied range delta does not reproduce its target")]
    TargetMismatch,
    /// The delta's bytes are not a well-formed delta.
    #[error("malformed range delta: {0}")]
    Malformed(&'static str),
}

/// The encoder's configuration. Neither field changes what a receiver needs: the patch cap only
/// changes which edits the sender writes, and the snapshot cap only refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeDeltaConfig {
    /// The largest target a delta may describe, in total range bytes.
    pub max_snapshot_bytes: usize,
    /// Ranges whose base or target is longer than this are replaced, never patched.
    pub patch_max_bytes: usize,
}

impl Default for RangeDeltaConfig {
    fn default() -> Self {
        Self {
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            patch_max_bytes: DEFAULT_PATCH_MAX_BYTES,
        }
    }
}

/// One delta's contents, by op.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeDeltaStats {
    /// The delta's length in bytes.
    pub bytes: usize,
    /// Ranges kept unchanged.
    pub kept: u32,
    /// Ranges patched with byte edits.
    pub patched: u32,
    /// Ranges replaced whole.
    pub replaced: u32,
    /// Base ranges dropped.
    pub dropped: u32,
    /// Ranges inserted.
    pub inserted: u32,
    /// The target's range count.
    pub target_ranges: u32,
    /// The target's total range bytes.
    pub target_bytes: u64,
}

const FINGERPRINT_SEED: u64 = 0x243F_6A88_85A3_08D3;
const RANGE_HASH_SEED: u64 = 0x1319_8A2E_0370_7344;

/// One mixing step of the range hash and the snapshot fingerprint: integer only, the same on every
/// platform.
fn mix(h: u64, v: u64) -> u64 {
    let x = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^ (x >> 32)
}

/// A range's hash: a fast non-cryptographic hash over its length and 8-byte words. It only screens
/// comparisons (equal hashes still compare bytes) and catches a delta applied to the wrong base.
fn range_hash(bytes: &[u8]) -> u64 {
    let mut h = mix(RANGE_HASH_SEED, bytes.len() as u64);
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        h = mix(h, u64::from_le_bytes(*word));
    }
    if !rest.is_empty() {
        let mut word = [0u8; 8];
        word[..rest.len()].copy_from_slice(rest);
        h = mix(h, u64::from_le_bytes(word));
    }
    let h = (h ^ (h >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^ (h >> 32)
}

/// Folds one range into a running fingerprint.
fn fold_range(fp: u64, key: RangeKey, len: usize, hash: u64) -> u64 {
    let fp = mix(fp, u64::from(key.kind));
    let fp = mix(fp, key.sub);
    let fp = mix(fp, len as u64);
    mix(fp, hash)
}

/// A snapshot: keyed byte ranges in strictly increasing key order, each hashed when pushed. Clearing
/// keeps the buffers, so a snapshot rebuilt every send tick allocates nothing once grown.
#[derive(Debug, Clone)]
pub struct RangeSnapshot {
    keys: Vec<RangeKey>,
    /// End offset of each range in `data`.
    ends: Vec<usize>,
    hashes: Vec<u64>,
    data: Vec<u8>,
    /// The fingerprint folded over every range so far (the count is folded in by `fingerprint`).
    fold: u64,
    max_bytes: usize,
}

impl Default for RangeSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for RangeSnapshot {
    /// Two snapshots are equal when they hold the same keys and bytes (the caps may differ).
    fn eq(&self, other: &Self) -> bool {
        self.keys == other.keys && self.ends == other.ends && self.data == other.data
    }
}

impl Eq for RangeSnapshot {}

/// The empty base a full snapshot is encoded against.
static EMPTY: RangeSnapshot = RangeSnapshot::empty(DEFAULT_MAX_SNAPSHOT_BYTES);

impl RangeSnapshot {
    const fn empty(max_bytes: usize) -> Self {
        Self {
            keys: Vec::new(),
            ends: Vec::new(),
            hashes: Vec::new(),
            data: Vec::new(),
            fold: FINGERPRINT_SEED,
            max_bytes,
        }
    }

    /// An empty snapshot with the default cap ([`DEFAULT_MAX_SNAPSHOT_BYTES`]).
    pub const fn new() -> Self {
        Self::empty(DEFAULT_MAX_SNAPSHOT_BYTES)
    }

    /// An empty snapshot whose total range bytes may not pass `max_bytes`.
    pub const fn with_max_bytes(max_bytes: usize) -> Self {
        Self::empty(max_bytes)
    }

    /// The cap on total range bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Sets the cap on total range bytes (checked by later pushes and by [`apply_range_delta`]).
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// Removes every range, keeping the buffers.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.ends.clear();
        self.hashes.clear();
        self.data.clear();
        self.fold = FINGERPRINT_SEED;
    }

    /// Appends a range. Refuses a key not after the last one, a range longer than a `u32` length and a
    /// range that would take the snapshot past its cap; a refused push leaves the snapshot unchanged.
    pub fn push(&mut self, key: RangeKey, bytes: &[u8]) -> Result<(), RangeDeltaError> {
        self.check_key(key)?;
        self.check_len(bytes.len())?;
        let start = self.data.len();
        self.data.extend_from_slice(bytes);
        self.commit(key, start);
        Ok(())
    }

    /// The number of ranges.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the snapshot holds no range.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The total bytes of every range.
    pub fn total_bytes(&self) -> usize {
        self.data.len()
    }

    /// The key of range `index`.
    pub fn key(&self, index: usize) -> Option<RangeKey> {
        self.keys.get(index).copied()
    }

    /// The bytes of range `index`.
    pub fn range(&self, index: usize) -> Option<&[u8]> {
        let end = *self.ends.get(index)?;
        self.data.get(self.start(index)..end)
    }

    /// The bytes of the range keyed `key` (a binary search).
    pub fn get(&self, key: RangeKey) -> Option<&[u8]> {
        let index = self.keys.binary_search(&key).ok()?;
        self.range(index)
    }

    /// Every range in key order.
    pub fn iter(&self) -> impl Iterator<Item = (RangeKey, &[u8])> + '_ {
        (0..self.keys.len()).filter_map(|i| Some((self.keys[i], self.range(i)?)))
    }

    /// The snapshot's fingerprint: every key, length and range hash, and the count. A delta records its
    /// base's and target's fingerprints so a receiver refuses one applied to the wrong base.
    pub fn fingerprint(&self) -> u64 {
        mix(self.fold, self.keys.len() as u64)
    }

    /// Replaces this snapshot's ranges with `target` over `shared` (the merged view, as a receiver
    /// holds it after applying a delta toward it), keeping the buffers and this snapshot's cap. A
    /// target over the cap is refused and leaves the snapshot empty.
    pub fn assign_target(
        &mut self,
        shared: &RangeSnapshot,
        target: DeltaTarget<'_>,
    ) -> Result<(), RangeDeltaError> {
        // Walk oversized input so the first range crossing the cap determines the error
        // and a refused assignment always leaves the destination empty.
        let unchanged = match target {
            DeltaTarget::Shared => true,
            DeltaTarget::View(view) => view.is_empty(),
        };
        if unchanged && shared.data.len() <= self.max_bytes {
            self.copy_from_snapshot(shared);
            return Ok(());
        }
        self.clear();
        let mut cursor = TargetCursor::new(shared, target);
        while let Some(range) = cursor.next_range() {
            if let Err(e) = self.check_len(range.bytes.len()) {
                self.clear();
                return Err(e);
            }
            let start = self.data.len();
            self.data.extend_from_slice(range.bytes);
            self.keys.push(range.key);
            self.ends.push(self.data.len());
            self.hashes.push(range.hash);
            self.fold = fold_range(self.fold, range.key, self.data.len() - start, range.hash);
        }
        Ok(())
    }

    /// Copies all ranges, hashes and the running fingerprint from `other`, reusing existing
    /// buffer capacities without re-hashing or re-folding.
    pub(crate) fn copy_from_snapshot(&mut self, other: &RangeSnapshot) {
        self.keys.clear();
        self.keys.extend_from_slice(&other.keys);
        self.ends.clear();
        self.ends.extend_from_slice(&other.ends);
        self.hashes.clear();
        self.hashes.extend_from_slice(&other.hashes);
        self.data.clear();
        self.data.extend_from_slice(&other.data);
        self.fold = other.fold;
    }

    fn start(&self, index: usize) -> usize {
        match index.checked_sub(1) {
            Some(prev) => self.ends.get(prev).copied().unwrap_or(0),
            None => 0,
        }
    }

    fn hash(&self, index: usize) -> u64 {
        self.hashes.get(index).copied().unwrap_or(0)
    }

    /// The index of the range keyed `key`.
    pub(crate) fn index_of(&self, key: RangeKey) -> Option<usize> {
        self.keys.binary_search(&key).ok()
    }

    /// Range `index` with its key and hash.
    pub(crate) fn at(&self, index: usize) -> Option<TargetRange<'_>> {
        Some(TargetRange {
            key: self.key(index)?,
            bytes: self.range(index)?,
            hash: self.hash(index),
        })
    }

    /// The range keyed `key` with its hash.
    pub(crate) fn find(&self, key: RangeKey) -> Option<TargetRange<'_>> {
        self.at(self.index_of(key)?)
    }

    fn check_key(&self, key: RangeKey) -> Result<(), RangeDeltaError> {
        match self.keys.last() {
            Some(&previous) if key <= previous => Err(RangeDeltaError::KeyOrder {
                index: self.keys.len(),
                previous,
                key,
            }),
            _ => Ok(()),
        }
    }

    fn check_len(&self, len: usize) -> Result<(), RangeDeltaError> {
        if u32::try_from(len).is_err() {
            return Err(RangeDeltaError::RangeTooLong { len });
        }
        let total = self.data.len().saturating_add(len);
        if total > self.max_bytes {
            return Err(RangeDeltaError::SnapshotTooLarge {
                bytes: total as u64,
                cap: self.max_bytes,
            });
        }
        Ok(())
    }

    /// Records the range whose bytes were appended from `start`.
    fn commit(&mut self, key: RangeKey, start: usize) {
        let bytes = self.data.get(start..).unwrap_or(&[]);
        let hash = range_hash(bytes);
        self.fold = fold_range(self.fold, key, bytes.len(), hash);
        self.keys.push(key);
        self.ends.push(self.data.len());
        self.hashes.push(hash);
    }
}

/// One recipient's view of a send tick's canonical snapshot: only the ranges that differ. A set range
/// replaces the canonical range with the same key or adds a range the canonical state lacks; a hidden
/// key removes the canonical range from this view. Keys strictly increase, as in a snapshot.
#[derive(Debug, Clone, Default)]
pub struct RangeView {
    keys: Vec<RangeKey>,
    ends: Vec<usize>,
    hashes: Vec<u64>,
    /// Whether each entry sets a range (otherwise it hides the key).
    present: Vec<bool>,
    data: Vec<u8>,
}

impl RangeView {
    /// An empty view (the canonical snapshot unchanged).
    pub const fn new() -> Self {
        Self {
            keys: Vec::new(),
            ends: Vec::new(),
            hashes: Vec::new(),
            present: Vec::new(),
            data: Vec::new(),
        }
    }

    /// Removes every entry, keeping the buffers.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.ends.clear();
        self.hashes.clear();
        self.present.clear();
        self.data.clear();
    }

    /// Sets the range keyed `key` to `bytes` in this view.
    pub fn set(&mut self, key: RangeKey, bytes: &[u8]) -> Result<(), RangeDeltaError> {
        self.check_key(key)?;
        if u32::try_from(bytes.len()).is_err() {
            return Err(RangeDeltaError::RangeTooLong { len: bytes.len() });
        }
        self.data.extend_from_slice(bytes);
        self.keys.push(key);
        self.ends.push(self.data.len());
        self.hashes.push(range_hash(bytes));
        self.present.push(true);
        Ok(())
    }

    /// Hides the range keyed `key` from this view.
    pub fn hide(&mut self, key: RangeKey) -> Result<(), RangeDeltaError> {
        self.check_key(key)?;
        self.keys.push(key);
        self.ends.push(self.data.len());
        self.hashes.push(0);
        self.present.push(false);
        Ok(())
    }

    /// The number of entries (set and hidden).
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the view changes nothing.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn check_key(&self, key: RangeKey) -> Result<(), RangeDeltaError> {
        match self.keys.last() {
            Some(&previous) if key <= previous => Err(RangeDeltaError::KeyOrder {
                index: self.keys.len(),
                previous,
                key,
            }),
            _ => Ok(()),
        }
    }

    /// The total bytes of the set ranges.
    pub(crate) fn total_bytes(&self) -> usize {
        self.data.len()
    }

    /// The entry keyed `key`: `Some(None)` when it hides the key.
    pub(crate) fn find(&self, key: RangeKey) -> Option<Option<TargetRange<'_>>> {
        let index = self.keys.binary_search(&key).ok()?;
        self.entry(index).map(|(_, range)| range)
    }

    /// Entry `index`: its key, and its range when it sets one.
    pub(crate) fn entry(&self, index: usize) -> Option<(RangeKey, Option<TargetRange<'_>>)> {
        let key = *self.keys.get(index)?;
        if !self.present.get(index).copied().unwrap_or(false) {
            return Some((key, None));
        }
        let start = index
            .checked_sub(1)
            .and_then(|p| self.ends.get(p).copied())
            .unwrap_or(0);
        let end = *self.ends.get(index)?;
        let bytes = self.data.get(start..end)?;
        let hash = self.hashes.get(index).copied().unwrap_or(0);
        Some((key, Some(TargetRange { key, bytes, hash })))
    }
}

/// What a recipient's delta encodes toward.
#[derive(Debug, Clone, Copy, Default)]
pub enum DeltaTarget<'a> {
    /// The canonical snapshot, unchanged.
    #[default]
    Shared,
    /// The canonical snapshot with this view's ranges set or hidden.
    View(&'a RangeView),
}

/// One range of a walked snapshot, borrowed from the canonical snapshot or a view.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TargetRange<'a> {
    pub(crate) key: RangeKey,
    pub(crate) bytes: &'a [u8],
    pub(crate) hash: u64,
}

impl TargetRange<'_> {
    /// Whether both ranges hold the same bytes.
    pub(crate) fn same_bytes(&self, other: &TargetRange<'_>) -> bool {
        self.hash == other.hash && self.bytes == other.bytes
    }
}

/// A snapshot read as its ranges in strictly increasing key order, whether or not it is stored as one.
pub(crate) trait RangeWalk<'a> {
    /// The next range, or `None` at (and after) the end.
    fn next_range(&mut self) -> Option<TargetRange<'a>>;
}

/// Walks the canonical snapshot and a view together in key order: the merged target, never built.
pub(crate) struct TargetCursor<'a> {
    shared: &'a RangeSnapshot,
    view: Option<&'a RangeView>,
    i: usize,
    j: usize,
}

impl<'a> TargetCursor<'a> {
    pub(crate) fn new(shared: &'a RangeSnapshot, target: DeltaTarget<'a>) -> Self {
        let view = match target {
            DeltaTarget::Shared => None,
            DeltaTarget::View(view) => Some(view),
        };
        Self {
            shared,
            view,
            i: 0,
            j: 0,
        }
    }

    fn shared_range(&mut self) -> Option<TargetRange<'a>> {
        let index = self.i;
        self.i += 1;
        self.shared.at(index)
    }
}

impl<'a> RangeWalk<'a> for TargetCursor<'a> {
    fn next_range(&mut self) -> Option<TargetRange<'a>> {
        loop {
            let shared_key = self.shared.key(self.i);
            let entry = self.view.and_then(|view| view.entry(self.j));
            let (view_key, range) = match entry {
                None => return shared_key.and_then(|_| self.shared_range()),
                Some(entry) => entry,
            };
            match shared_key.map(|k| view_key.cmp(&k)) {
                Some(Ordering::Greater) => return self.shared_range(),
                Some(Ordering::Equal) => {
                    self.i += 1;
                    self.j += 1;
                }
                Some(Ordering::Less) | None => self.j += 1,
            }
            if range.is_some() {
                return range;
            }
        }
    }
}

/// Appends `v` as a LEB128 varint.
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The length of `v` as a LEB128 varint.
fn varint_len(v: u64) -> usize {
    ((64 - (v | 1).leading_zeros()) as usize).div_ceil(7)
}

/// One edit of a patch: copy `skip` base bytes, skip `delete` base bytes, then insert the `insert`
/// target bytes starting at `at`.
#[derive(Debug, Clone, Copy)]
struct Edit {
    skip: usize,
    delete: usize,
    at: usize,
    insert: usize,
}

/// Fills `edits` with the patch turning `a` into `b` (the module docs give the rule).
fn diff_into(a: &[u8], b: &[u8], edits: &mut Vec<Edit>) {
    edits.clear();
    if a.len() != b.len() {
        let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let room = a.len().min(b.len()) - prefix;
        let suffix = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(room)
            .take_while(|(x, y)| x == y)
            .count();
        edits.push(Edit {
            skip: prefix,
            delete: a.len() - prefix - suffix,
            at: prefix,
            insert: b.len() - prefix - suffix,
        });
        return;
    }
    let n = a.len();
    let differs = |i: usize| a.get(i) != b.get(i);
    let mut last_end = 0;
    let mut i = 0;
    while i < n {
        if !differs(i) {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        loop {
            while end < n && differs(end) {
                end += 1;
            }
            let mut gap_end = end;
            while gap_end < n && !differs(gap_end) && gap_end - end <= PATCH_MERGE_GAP {
                gap_end += 1;
            }
            if gap_end < n && differs(gap_end) && gap_end - end <= PATCH_MERGE_GAP {
                end = gap_end;
            } else {
                break;
            }
        }
        edits.push(Edit {
            skip: start - last_end,
            delete: end - start,
            at: start,
            insert: end - start,
        });
        last_end = end;
        i = end;
    }
}

/// The encoded size of a patch op with `edits`.
fn patch_size(edits: &[Edit]) -> usize {
    let mut size = 1 + varint_len(edits.len() as u64);
    for e in edits {
        size +=
            varint_len(e.skip as u64) + varint_len(e.delete as u64) + varint_len(e.insert as u64) + e.insert;
    }
    size
}

/// The reusable state of one recipient's delta encode: its op buffer and patch scratch. Encoding with
/// it allocates nothing once its buffers have grown.
#[derive(Debug, Clone, Default)]
pub struct RangeDeltaEncoder {
    config: RangeDeltaConfig,
    ops: Vec<u8>,
    edits: Vec<Edit>,
}

/// A pending run of keep or drop ops.
#[derive(Debug, Clone, Copy)]
struct Run {
    op: u8,
    count: u64,
}

/// Reusable encoded delta state after walking a shared public prefix of keys (ADR-17260).
/// Every subsequent range passed to [`RangeDeltaEncoder::finish_from_prefix`] must have keys
/// strictly greater than every key in the prefix; the resulting bytes are bit-for-bit identical
/// to walking both halves together in [`RangeDeltaEncoder::encode_walks`].
#[derive(Debug, Clone, Default)]
pub(crate) struct RangeDeltaPrefix {
    ops: Vec<u8>,
    run: Option<Run>,
    base_fold: u64,
    base_count: u64,
    fold: u64,
    count: u64,
    total: u64,
    stats: RangeDeltaStats,
}

/// Running state threaded through the merge walk of [`RangeDeltaEncoder`].
#[derive(Debug, Clone, Copy)]
struct WalkState {
    run: Option<Run>,
    base_fold: u64,
    base_count: u64,
    fold: u64,
    count: u64,
    total: u64,
    stats: RangeDeltaStats,
}

impl WalkState {
    fn new() -> Self {
        Self {
            run: None,
            base_fold: FINGERPRINT_SEED,
            base_count: 0,
            fold: FINGERPRINT_SEED,
            count: 0,
            total: 0,
            stats: RangeDeltaStats::default(),
        }
    }
}

impl RangeDeltaEncoder {
    /// An encoder with `config`.
    pub fn new(config: RangeDeltaConfig) -> Self {
        Self {
            config,
            ops: Vec::new(),
            edits: Vec::new(),
        }
    }

    /// The encoder's configuration.
    pub fn config(&self) -> RangeDeltaConfig {
        self.config
    }

    /// Writes into `out` (cleared first) the delta from `base` (`None`: a full snapshot) to `target`
    /// over the canonical snapshot `shared`. Refuses a target over the snapshot cap; `out` is then
    /// empty.
    pub fn encode(
        &mut self,
        shared: &RangeSnapshot,
        base: Option<&RangeSnapshot>,
        target: DeltaTarget<'_>,
        out: &mut Vec<u8>,
    ) -> Result<RangeDeltaStats, RangeDeltaError> {
        let base = base.unwrap_or(&EMPTY);
        self.encode_walks(
            &mut TargetCursor::new(base, DeltaTarget::Shared),
            Some(base.fingerprint()),
            &mut TargetCursor::new(shared, target),
            out,
        )
    }

    /// [`Self::encode`] over two walks. The bytes depend only on the ranges the walks yield. A
    /// `base_fingerprint` of `None` is folded from the base walk.
    pub(crate) fn encode_walks<'b, 't>(
        &mut self,
        base: &mut impl RangeWalk<'b>,
        base_fingerprint: Option<u64>,
        target: &mut impl RangeWalk<'t>,
        out: &mut Vec<u8>,
    ) -> Result<RangeDeltaStats, RangeDeltaError> {
        out.clear();
        self.ops.clear();
        let mut state = WalkState::new();
        self.encode_loop(base, base_fingerprint.is_none(), target, &mut state)?;
        Ok(self.finalize_delta(base_fingerprint, state, out))
    }

    /// Encodes a shared key-prefix walk into `prefix` without flushing trailing runs or writing
    /// the header, so many recipients sharing the same public ranges can reuse the prefix in
    /// [`Self::finish_from_prefix`] (ADR-17260).
    pub(crate) fn encode_prefix<'b, 't>(
        &mut self,
        base: &mut impl RangeWalk<'b>,
        target: &mut impl RangeWalk<'t>,
        prefix: &mut RangeDeltaPrefix,
    ) -> Result<(), RangeDeltaError> {
        self.ops.clear();
        let mut state = WalkState::new();
        self.encode_loop(base, true, target, &mut state)?;
        prefix.ops.clear();
        prefix.ops.extend_from_slice(&self.ops);
        prefix.run = state.run;
        prefix.base_fold = state.base_fold;
        prefix.base_count = state.base_count;
        prefix.fold = state.fold;
        prefix.count = state.count;
        prefix.total = state.total;
        prefix.stats = state.stats;
        Ok(())
    }

    /// Continues encoding from `prefix` over the strictly higher-keyed tail walks (`base`,
    /// `target`) and writes the complete `range-delta` v1 packet into `out` (ADR-17260).
    pub(crate) fn finish_from_prefix<'b, 't>(
        &mut self,
        prefix: &RangeDeltaPrefix,
        base: &mut impl RangeWalk<'b>,
        target: &mut impl RangeWalk<'t>,
        out: &mut Vec<u8>,
    ) -> Result<RangeDeltaStats, RangeDeltaError> {
        out.clear();
        self.ops.clear();
        self.ops.extend_from_slice(&prefix.ops);
        let mut state = WalkState {
            run: prefix.run,
            base_fold: prefix.base_fold,
            base_count: prefix.base_count,
            fold: prefix.fold,
            count: prefix.count,
            total: prefix.total,
            stats: prefix.stats,
        };
        self.encode_loop(base, true, target, &mut state)?;
        Ok(self.finalize_delta(None, state, out))
    }

    fn encode_loop<'b, 't>(
        &mut self,
        base: &mut impl RangeWalk<'b>,
        fold_base: bool,
        target: &mut impl RangeWalk<'t>,
        state: &mut WalkState,
    ) -> Result<(), RangeDeltaError> {
        let mut next = target.next_range();
        let mut old = base.next_range();
        loop {
            let order = match (old, next) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(o), Some(t)) => o.key.cmp(&t.key),
            };
            let matched = old.filter(|_| order != Ordering::Greater);
            if let Some(o) = matched {
                if fold_base {
                    state.base_fold = fold_range(state.base_fold, o.key, o.bytes.len(), o.hash);
                    state.base_count += 1;
                }
                old = base.next_range();
            }
            if order == Ordering::Less {
                self.push_run(&mut state.run, OP_DROP);
                state.stats.dropped += 1;
                continue;
            }
            let Some(t) = next else { break };
            state.fold = fold_range(state.fold, t.key, t.bytes.len(), t.hash);
            state.count += 1;
            state.total += t.bytes.len() as u64;
            if state.total > self.config.max_snapshot_bytes as u64 {
                self.ops.clear();
                return Err(RangeDeltaError::SnapshotTooLarge {
                    bytes: state.total,
                    cap: self.config.max_snapshot_bytes,
                });
            }
            if let Some(o) = matched {
                if o.same_bytes(&t) {
                    self.push_run(&mut state.run, OP_KEEP);
                    state.stats.kept += 1;
                } else {
                    self.flush_run(&mut state.run);
                    if self.change(o.bytes, t.bytes) {
                        state.stats.patched += 1;
                    } else {
                        state.stats.replaced += 1;
                    }
                }
            } else {
                self.flush_run(&mut state.run);
                self.ops.push(OP_INSERT);
                put_varint(&mut self.ops, u64::from(t.key.kind));
                put_varint(&mut self.ops, t.key.sub);
                put_varint(&mut self.ops, t.bytes.len() as u64);
                self.ops.extend_from_slice(t.bytes);
                state.stats.inserted += 1;
            }
            next = target.next_range();
        }
        Ok(())
    }

    fn finalize_delta(
        &mut self,
        base_fingerprint: Option<u64>,
        mut state: WalkState,
        out: &mut Vec<u8>,
    ) -> RangeDeltaStats {
        self.flush_run(&mut state.run);
        out.reserve(FIXED_HEADER_BYTES + 20 + self.ops.len());
        out.extend_from_slice(&RANGE_DELTA_MAGIC);
        out.extend_from_slice(&RANGE_DELTA_VERSION.to_le_bytes());
        out.push(0);
        let base_fingerprint = base_fingerprint.unwrap_or_else(|| mix(state.base_fold, state.base_count));
        out.extend_from_slice(&base_fingerprint.to_le_bytes());
        out.extend_from_slice(&mix(state.fold, state.count).to_le_bytes());
        put_varint(out, state.count);
        put_varint(out, state.total);
        out.extend_from_slice(&self.ops);
        state.stats.bytes = out.len();
        state.stats.target_ranges = u32::try_from(state.count).unwrap_or(u32::MAX);
        state.stats.target_bytes = state.total;
        state.stats
    }

    /// Writes the op for a changed range: a patch when the size rule picks it (returns `true`),
    /// otherwise a replacement.
    fn change(&mut self, old: &[u8], new: &[u8]) -> bool {
        let cap = self.config.patch_max_bytes;
        if old.len() <= cap && new.len() <= cap {
            diff_into(old, new, &mut self.edits);
            let replace = 1 + varint_len(new.len() as u64) + new.len();
            if patch_size(&self.edits) < replace {
                self.ops.push(OP_PATCH);
                put_varint(&mut self.ops, self.edits.len() as u64);
                for e in &self.edits {
                    put_varint(&mut self.ops, e.skip as u64);
                    put_varint(&mut self.ops, e.delete as u64);
                    put_varint(&mut self.ops, e.insert as u64);
                    self.ops
                        .extend_from_slice(new.get(e.at..e.at + e.insert).unwrap_or(&[]));
                }
                return true;
            }
        }
        self.ops.push(OP_REPLACE);
        put_varint(&mut self.ops, new.len() as u64);
        self.ops.extend_from_slice(new);
        false
    }

    fn push_run(&mut self, run: &mut Option<Run>, op: u8) {
        match run {
            Some(r) if r.op == op => r.count += 1,
            _ => {
                self.flush_run(run);
                *run = Some(Run { op, count: 1 });
            }
        }
    }

    fn flush_run(&mut self, run: &mut Option<Run>) {
        if let Some(r) = run.take() {
            self.ops.push(r.op);
            put_varint(&mut self.ops, r.count);
        }
    }
}

/// Encodes one delta with a one-off encoder (see [`RangeDeltaEncoder::encode`]).
pub fn encode_range_delta(
    shared: &RangeSnapshot,
    base: Option<&RangeSnapshot>,
    target: DeltaTarget<'_>,
    config: RangeDeltaConfig,
) -> Result<Vec<u8>, RangeDeltaError> {
    let mut out = Vec::new();
    RangeDeltaEncoder::new(config).encode(shared, base, target, &mut out)?;
    Ok(out)
}

/// A cursor over delta bytes; every read refuses running past the end.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], RangeDeltaError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(RangeDeltaError::Malformed("length overflow"))?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(RangeDeltaError::Malformed("cut short"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, RangeDeltaError> {
        self.take(1)?
            .first()
            .copied()
            .ok_or(RangeDeltaError::Malformed("cut short"))
    }

    fn read_u32(&mut self) -> Result<u32, RangeDeltaError> {
        let mut word = [0u8; 4];
        word.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(word))
    }

    fn read_u64(&mut self) -> Result<u64, RangeDeltaError> {
        let mut word = [0u8; 8];
        word.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(word))
    }

    fn varint(&mut self) -> Result<u64, RangeDeltaError> {
        let mut value: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = self.read_u8()?;
            if shift == 63 && byte > 1 {
                return Err(RangeDeltaError::Malformed("varint overflow"));
            }
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift > 63 {
                return Err(RangeDeltaError::Malformed("varint overflow"));
            }
        }
    }

    fn range_len(&mut self) -> Result<usize, RangeDeltaError> {
        let v = self.varint()?;
        let len = u32::try_from(v).map_err(|_| RangeDeltaError::Malformed("range length over u32"))?;
        Ok(len as usize)
    }

    fn read_count(&mut self) -> Result<usize, RangeDeltaError> {
        let v = self.varint()?;
        usize::try_from(v).map_err(|_| RangeDeltaError::Malformed("count overflow"))
    }

    fn done(&self) -> bool {
        self.pos >= self.bytes.len()
    }
}

/// Reads the format version of delta bytes: `Ok(None)` when they do not start with
/// [`RANGE_DELTA_MAGIC`].
pub fn range_delta_version(bytes: &[u8]) -> Result<Option<u32>, RangeDeltaError> {
    if bytes.get(..4) != Some(&RANGE_DELTA_MAGIC[..]) {
        return Ok(None);
    }
    let mut reader = Reader { bytes, pos: 4 };
    Ok(Some(reader.read_u32()?))
}

/// Applies `delta` to `base` (`None`: a full snapshot), writing the target into `out` (cleared
/// first; `out`'s cap bounds the target). Refuses malformed bytes, a delta encoded against another base
/// and a result that does not match the target's recorded fingerprint, never panicking; `out` then
/// holds a partial result the caller must not use.
pub fn apply_range_delta(
    base: Option<&RangeSnapshot>,
    delta: &[u8],
    out: &mut RangeSnapshot,
) -> Result<(), RangeDeltaError> {
    out.clear();
    let base = base.unwrap_or(&EMPTY);
    let mut r = Reader { bytes: delta, pos: 0 };
    if r.take(4).map_err(|_| RangeDeltaError::BadMagic)? != RANGE_DELTA_MAGIC {
        return Err(RangeDeltaError::BadMagic);
    }
    let version = r.read_u32()?;
    if version != RANGE_DELTA_VERSION {
        return Err(RangeDeltaError::UnsupportedVersion {
            got: version,
            supported: RANGE_DELTA_VERSION,
        });
    }
    if r.read_u8()? != 0 {
        return Err(RangeDeltaError::Malformed("unknown flags"));
    }
    let base_fp = r.read_u64()?;
    let target_fp = r.read_u64()?;
    let target_ranges = r.read_count()?;
    let target_bytes = r.varint()?;
    if base_fp != base.fingerprint() {
        return Err(RangeDeltaError::BaseMismatch);
    }
    if target_bytes > out.max_bytes as u64 {
        return Err(RangeDeltaError::SnapshotTooLarge {
            bytes: target_bytes,
            cap: out.max_bytes,
        });
    }
    // Every target range is a kept base range or costs at least one delta byte, so a larger count is
    // a lie that must not size an allocation.
    if target_ranges > base.len().saturating_add(delta.len()) {
        return Err(RangeDeltaError::Malformed(
            "target range count past what the delta can hold",
        ));
    }
    // The same holds for the bytes: each comes from the base or from the delta.
    if target_bytes > base.total_bytes().saturating_add(delta.len()) as u64 {
        return Err(RangeDeltaError::Malformed(
            "target size past what the base and the delta can hold",
        ));
    }
    out.keys.reserve(target_ranges);
    out.ends.reserve(target_ranges);
    out.hashes.reserve(target_ranges);
    out.data.reserve(target_bytes as usize);
    let mut b = 0usize;
    while !r.done() {
        match r.read_u8()? {
            op @ (OP_KEEP | OP_DROP) => {
                let n = r.read_count()?;
                let end = b.checked_add(n).filter(|&end| n > 0 && end <= base.len());
                let Some(end) = end else {
                    return Err(RangeDeltaError::Malformed("run past the base"));
                };
                if op == OP_KEEP {
                    for index in b..end {
                        let key = base
                            .key(index)
                            .ok_or(RangeDeltaError::Malformed("run past the base"))?;
                        let bytes = base.range(index).unwrap_or(&[]);
                        out.check_key(key)?;
                        out.check_len(bytes.len())?;
                        out.data.extend_from_slice(bytes);
                        out.keys.push(key);
                        out.ends.push(out.data.len());
                        out.hashes.push(base.hash(index));
                        out.fold = fold_range(out.fold, key, bytes.len(), base.hash(index));
                    }
                }
                b = end;
            }
            OP_INSERT => {
                let kind =
                    u32::try_from(r.varint()?).map_err(|_| RangeDeltaError::Malformed("kind over u32"))?;
                let key = RangeKey::new(kind, r.varint()?);
                let len = r.range_len()?;
                let bytes = r.take(len)?;
                out.push(key, bytes)?;
            }
            OP_REPLACE => {
                let key = base
                    .key(b)
                    .ok_or(RangeDeltaError::Malformed("replace past the base"))?;
                let len = r.range_len()?;
                let bytes = r.take(len)?;
                out.push(key, bytes)?;
                b += 1;
            }
            OP_PATCH => {
                let key = base
                    .key(b)
                    .ok_or(RangeDeltaError::Malformed("patch past the base"))?;
                let old = base.range(b).unwrap_or(&[]);
                out.check_key(key)?;
                let start = out.data.len();
                let applied = apply_patch(&mut r, old, out);
                if let Err(e) = applied {
                    out.data.truncate(start);
                    return Err(e);
                }
                let len = out.data.len() - start;
                if u32::try_from(len).is_err() {
                    out.data.truncate(start);
                    return Err(RangeDeltaError::RangeTooLong { len });
                }
                out.commit(key, start);
                b += 1;
            }
            _ => return Err(RangeDeltaError::Malformed("unknown op")),
        }
    }
    if b != base.len() {
        return Err(RangeDeltaError::Malformed("the ops do not cover the base"));
    }
    if out.len() != target_ranges || out.total_bytes() as u64 != target_bytes {
        return Err(RangeDeltaError::Malformed("target counts do not match"));
    }
    if out.fingerprint() != target_fp {
        return Err(RangeDeltaError::TargetMismatch);
    }
    Ok(())
}

/// Applies one patch op's edits to `old`, appending the result to `out`'s data.
fn apply_patch(r: &mut Reader<'_>, old: &[u8], out: &mut RangeSnapshot) -> Result<(), RangeDeltaError> {
    let edits = r.read_count()?;
    let mut pos = 0usize;
    for _ in 0..edits {
        let skip = r.read_count()?;
        let delete = r.read_count()?;
        let insert = r.read_count()?;
        let copy_end = pos.checked_add(skip).filter(|&e| e <= old.len());
        let Some(copy_end) = copy_end else {
            return Err(RangeDeltaError::Malformed("patch copies past the base range"));
        };
        let del_end = copy_end.checked_add(delete).filter(|&e| e <= old.len());
        let Some(del_end) = del_end else {
            return Err(RangeDeltaError::Malformed("patch deletes past the base range"));
        };
        let bytes = r.take(insert)?;
        let grown = out.data.len().saturating_add(skip).saturating_add(insert);
        if grown > out.max_bytes {
            return Err(RangeDeltaError::SnapshotTooLarge {
                bytes: grown as u64,
                cap: out.max_bytes,
            });
        }
        out.data.extend_from_slice(old.get(pos..copy_end).unwrap_or(&[]));
        out.data.extend_from_slice(bytes);
        pos = del_end;
    }
    let rest = old.get(pos..).unwrap_or(&[]);
    let grown = out.data.len().saturating_add(rest.len());
    if grown > out.max_bytes {
        return Err(RangeDeltaError::SnapshotTooLarge {
            bytes: grown as u64,
            cap: out.max_bytes,
        });
    }
    out.data.extend_from_slice(rest);
    Ok(())
}

/// One recipient's job in a [`RangeDeltaBatch`]: the base it holds and the target to send.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecipientDelta<'a> {
    /// The snapshot the recipient acknowledged (`None`: send a full snapshot).
    pub base: Option<&'a RangeSnapshot>,
    /// What the recipient should hold after applying the delta.
    pub target: DeltaTarget<'a>,
}

/// Phase times of the last [`RangeDeltaBatch::run`] (wall-clock; never part of any output).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeBatchTimings {
    /// Workers the jobs were spread over (1 = serial on the caller).
    pub workers: usize,
    /// Recipients encoded.
    pub jobs: usize,
    /// Time from the first job's start to the last job's end, in nanoseconds.
    pub elapsed_ns: u64,
    /// The jobs' own times summed, in nanoseconds.
    pub job_ns: u64,
}

/// One recipient's reusable slot: its encoder, its output buffer and its last result.
#[derive(Debug, Default)]
struct Slot {
    encoder: RangeDeltaEncoder,
    out: Vec<u8>,
    result: Option<Result<RangeDeltaStats, RangeDeltaError>>,
    ns: u64,
}

/// Encodes one delta per recipient per send tick as jobs on the [`regia_core::tasks`] compute pool.
/// Slots (encoder state and output buffer) persist between runs, so a steady stream of sends allocates
/// nothing once the buffers have grown. Output bytes do not depend on the worker count.
#[derive(Debug)]
pub struct RangeDeltaBatch {
    config: RangeDeltaConfig,
    workers: usize,
    slots: Vec<Slot>,
    active: usize,
    timings: RangeBatchTimings,
}

impl Default for RangeDeltaBatch {
    fn default() -> Self {
        Self::new(RangeDeltaConfig::default())
    }
}

impl RangeDeltaBatch {
    /// A batch whose encoders use `config`, running on every compute pool thread.
    pub fn new(config: RangeDeltaConfig) -> Self {
        Self {
            config,
            workers: 0,
            slots: Vec::new(),
            active: 0,
            timings: RangeBatchTimings::default(),
        }
    }

    /// Sets how many workers [`Self::run`] spreads the recipients over: 0 uses every compute pool
    /// thread, 1 runs serially on the calling thread.
    pub fn set_workers(&mut self, workers: usize) {
        self.workers = workers;
    }

    /// The worker count [`Self::run`] uses (the setting, or the compute pool's thread count when the
    /// setting is 0).
    pub fn workers(&self) -> usize {
        if self.workers > 0 {
            self.workers
        } else {
            regia_core::tasks::ComputePool::get().thread_num().max(1)
        }
    }

    /// Encodes every recipient's delta toward its target over the canonical snapshot `shared`.
    /// Results and bytes are read back by recipient index with [`Self::result`] and [`Self::delta`].
    pub fn run(&mut self, shared: &RangeSnapshot, recipients: &[RecipientDelta<'_>]) {
        let workers = self.workers();
        let _span =
            tracing::trace_span!("regia_net::range_delta_batch", jobs = recipients.len(), workers).entered();
        let start = std::time::Instant::now();
        while self.slots.len() < recipients.len() {
            self.slots.push(Slot {
                encoder: RangeDeltaEncoder::new(self.config),
                ..Slot::default()
            });
        }
        self.active = recipients.len();
        let slots = &mut self.slots[..recipients.len()];
        let job = |index: usize, slot: &mut Slot| {
            let begin = std::time::Instant::now();
            slot.result = recipients
                .get(index)
                .map(|r| slot.encoder.encode(shared, r.base, r.target, &mut slot.out));
            if matches!(slot.result, Some(Err(_))) {
                slot.out.clear();
            }
            slot.ns = u64::try_from(begin.elapsed().as_nanos()).unwrap_or(u64::MAX);
        };
        if workers <= 1 || slots.len() <= 1 {
            for (index, slot) in slots.iter_mut().enumerate() {
                job(index, slot);
            }
        } else {
            let chunk = slots.len().div_ceil(workers);
            regia_core::tasks::par_chunks_mut(slots, chunk, |chunk_index, part| {
                for (offset, slot) in part.iter_mut().enumerate() {
                    job(chunk_index * chunk + offset, slot);
                }
            });
        }
        self.timings = RangeBatchTimings {
            workers,
            jobs: recipients.len(),
            elapsed_ns: u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
            job_ns: self.slots[..recipients.len()].iter().map(|s| s.ns).sum(),
        };
    }

    /// The number of recipients of the last run.
    pub fn len(&self) -> usize {
        self.active
    }

    /// Whether the last run had no recipient.
    pub fn is_empty(&self) -> bool {
        self.active == 0
    }

    /// Recipient `index`'s result in the last run.
    pub fn result(&self, index: usize) -> Option<&Result<RangeDeltaStats, RangeDeltaError>> {
        self.slots
            .get(index)
            .filter(|_| index < self.active)?
            .result
            .as_ref()
    }

    /// Recipient `index`'s delta bytes in the last run (empty when its encode was refused).
    pub fn delta(&self, index: usize) -> Option<&[u8]> {
        Some(
            self.slots
                .get(index)
                .filter(|_| index < self.active)?
                .out
                .as_slice(),
        )
    }

    /// Phase times of the last run.
    pub fn last_timings(&self) -> RangeBatchTimings {
        self.timings
    }
}

#[cfg(test)]
mod tests;
