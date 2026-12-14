// SPDX-License-Identifier: MPL-2.0
//! The snapshot byte codec: canonical little-endian field writers and a bounds-checked reader.
//!
//! A state that implements [`Codec`] writes itself with [`Writer`] and reads itself back with
//! [`Reader`]. The format has one encoding per value:
//!
//! - integers little-endian; an `f32` as its raw bits ([`f32::to_bits`]), so `-0.0` and every
//!   payload survive a round trip;
//! - a flag is the byte `0` or `1`; an `Option` is a flag, then the value;
//! - a length or count is a `u32`; a string is its byte length, then UTF-8;
//! - an [`EntityId`] is its index, then its generation.
//!
//! The reader is strict, so a state has exactly one byte form and two peers that agree on the
//! state agree on its bytes and its [`fnv1a`] hash:
//!
//! - a float read refuses non-finite values, a flag refuses bytes other than `0` and `1`;
//! - [`Reader::bounded_count`] refuses a count over its ceiling, or one the unread bytes cannot
//!   hold, before the caller allocates anything, so hostile input cannot make it reserve memory;
//! - [`Reader::counter64`] and [`Reader::counter32`] refuse values past half their range, so a
//!   restored tick counter cannot wrap on its next increment;
//! - [`Reader::next_id`] requires strictly ascending ids, so a keyed collection has one order;
//! - [`decode_canonical`] decodes, re-encodes and requires the same bytes, which refuses every
//!   input the decoder tolerates but the encoder would not write.
//!
//! [`Marks`] record which byte ranges of an encoding belong to which part of the state, as a
//! [`Layout`]; a delta encoder or a desync report diffs two snapshots by part.
//!
//! The codec sits under [`crate::Snapshot`]: [`put_det`] stores a codec value as one
//! length-prefixed blob inside a [`DetWriter`] and [`take_det`] reads it back with the canonical
//! check, so a state built on this codec frames, rings and hashes like every other `DetState`.
//!
//! # Forking a world from a snapshot
//!
//! A world that forks often (rollback, prediction, seeking a replay) splits into static data shared
//! behind an `Arc` (tables that never change during a match: class stats, hull geometry, terrain)
//! and the dynamic state its snapshot holds. A fork clones the `Arc`s and decodes only the dynamic
//! bytes, so it costs the size of the state, not the size of the tables, and it never mutates the
//! template it was forked from. The static data is not in the snapshot: a world must not fork from
//! a template whose statics differ from the ones the snapshot was written against, and a caller
//! that cannot rule that out compares a fingerprint of the statics first. Statics that do change
//! during a match belong in the snapshot. The pattern is not code in this crate;
//! `tests/snap_world.rs` builds a world this way and checks that forks share the statics
//! (`Arc::ptr_eq`), leave the template unchanged, and continue exactly as a world with its own copy.
//!
//! ```
//! use regia_phys_core::snap::{self, Reader, Writer};
//!
//! let mut w = Writer::new();
//! w.put_u32(7);
//! w.put_f32(-0.0);
//! w.put_opt_f32(None);
//! let bytes = w.finish().unwrap();
//! assert_eq!(bytes.len(), 9);
//!
//! let mut r = Reader::new(&bytes);
//! assert_eq!(r.u32(), Ok(7));
//! assert_eq!(r.f32().map(f32::to_bits), Ok((-0.0f32).to_bits()));
//! assert_eq!(r.opt_f32(), Ok(None));
//! assert_eq!(r.finish(), Ok(()));
//! assert_eq!(snap::fnv1a(&bytes), snap::fnv1a(&bytes));
//! ```

use std::fmt;
use std::ops::Range;

use crate::arena::EntityId;
use crate::linalg::Vec3;
use crate::state::{DetReader, DetStateError, DetWriter};

/// Why bytes could not be read as a snapshot, or a value could not be written.
///
/// The `Display` text is the same as the source format's, so logs from either side compare.
/// [`Error::code`] is a stable lowercase code for agent reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bytes do not start with the expected magic. Code `bad_magic`.
    BadMagic,
    /// The bytes carry a format version this build does not read. Code `unsupported_version`.
    UnsupportedVersion(u32),
    /// The bytes ended before a value, or a count promises more records than the bytes can hold.
    /// Code `truncated`.
    Truncated,
    /// A string is not UTF-8. Code `bad_utf8`.
    BadUtf8,
    /// A value is out of its domain: a count over its ceiling, a non-finite float, a flag byte other
    /// than `0` or `1`, ids out of order, a non-canonical encoding. Code `invalid`.
    Invalid(&'static str),
    /// Bytes were left after the value. Code `trailing_bytes`.
    TrailingBytes,
}

impl Error {
    /// Stable lowercase ASCII code: `bad_magic`, `unsupported_version`, `truncated`, `bad_utf8`,
    /// `invalid` or `trailing_bytes`.
    pub const fn code(&self) -> &'static str {
        match self {
            Error::BadMagic => "bad_magic",
            Error::UnsupportedVersion(_) => "unsupported_version",
            Error::Truncated => "truncated",
            Error::BadUtf8 => "bad_utf8",
            Error::Invalid(_) => "invalid",
            Error::TrailingBytes => "trailing_bytes",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadMagic => write!(f, "not a snapshot (bad magic)"),
            Error::UnsupportedVersion(v) => write!(f, "unsupported snapshot version {v}"),
            Error::Truncated => write!(f, "snapshot is truncated"),
            Error::BadUtf8 => write!(f, "snapshot string is not UTF-8"),
            Error::Invalid(what) => write!(f, "invalid snapshot: {what}"),
            Error::TrailingBytes => write!(f, "bytes after the end of the snapshot"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for DetStateError {
    /// A codec error inside a `DetState` blob is a broken value of that state: `bad_value` with the
    /// codec's message (the blob's own length was already checked by the `DetReader`).
    fn from(e: Error) -> Self {
        DetStateError::bad_value(e)
    }
}

/// FNV-1a 64-bit offset basis.
pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// The FNV-1a 64-bit hash of `bytes`: a fixed, portable checksum of a canonical encoding.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_extend(FNV_OFFSET, bytes)
}

/// Continue an FNV-1a hash with more bytes: `fnv1a_extend(fnv1a(a), b) == fnv1a(a ++ b)`.
pub fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// A value with one canonical byte form.
///
/// `decode` must accept exactly what `encode` writes; [`decode_canonical`] enforces that by
/// re-encoding.
pub trait Codec: Sized {
    /// Append this value's bytes.
    fn encode(&self, w: &mut Writer);
    /// Read a value written by [`Codec::encode`].
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error>;
}

/// Appends canonical field encodings to a byte buffer, backed by [`DetWriter`] so the crate uses
/// one little-endian byte encoding (ADR-14304).
///
/// Writing cannot fail except for a length over `u32::MAX`; that error is kept (the first one
/// wins) and returned by [`Writer::finish`], so encoders need no error plumbing.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    inner: DetWriter,
    error: Option<Error>,
}

impl Writer {
    /// An empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty writer with room for `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Writer {
            inner: DetWriter::with_capacity(capacity),
            error: None,
        }
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.inner.written()
    }

    /// Whether nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.inner.written() == 0
    }

    /// The bytes written so far (also when an error was recorded).
    pub fn as_bytes(&self) -> &[u8] {
        self.inner.as_bytes()
    }

    /// The first error recorded, if any.
    pub fn error(&self) -> Option<&Error> {
        self.error.as_ref()
    }

    /// The bytes, or the first error recorded while writing.
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        match self.error {
            Some(e) => Err(e),
            None => self
                .inner
                .into_bytes()
                .map_err(|_| Error::Invalid("length exceeds u32")),
        }
    }

    /// Record an error; the first one is kept.
    pub fn fail(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    /// One byte.
    pub fn put_u8(&mut self, v: u8) {
        self.inner.u8(v);
    }

    /// Bytes as they are, with no length.
    pub fn put_raw(&mut self, bytes: &[u8]) {
        self.inner.raw(bytes);
    }

    /// A `u32`, little-endian.
    pub fn put_u32(&mut self, v: u32) {
        self.inner.u32(v);
    }

    /// A `u64`, little-endian.
    pub fn put_u64(&mut self, v: u64) {
        self.inner.u64(v);
    }

    /// An `i32`, little-endian two's complement.
    pub fn put_i32(&mut self, v: i32) {
        self.inner.i32(v);
    }

    /// An `f32` as its raw bits, little-endian.
    pub fn put_f32(&mut self, v: f32) {
        self.inner.f32(v);
    }

    /// A flag: `1` for true, `0` for false.
    pub fn put_flag(&mut self, v: bool) {
        self.inner.bool(v);
    }

    /// A length or count as a `u32`. A value over `u32::MAX` writes nothing and records
    /// `Invalid("length exceeds u32")`.
    pub fn put_len(&mut self, n: usize) {
        match u32::try_from(n) {
            Ok(n) => self.inner.u32(n),
            Err(_) => self.fail(Error::Invalid("length exceeds u32")),
        }
    }

    /// A string: its byte length, then its UTF-8 bytes.
    pub fn put_str(&mut self, s: &str) {
        self.put_len(s.len());
        self.inner.raw(s.as_bytes());
    }

    /// `0`, or `1` and the `f32`.
    pub fn put_opt_f32(&mut self, v: Option<f32>) {
        match v {
            None => self.inner.u8(0),
            Some(v) => {
                self.inner.u8(1);
                self.put_f32(v);
            }
        }
    }

    /// `0`, or `1` and the `i32`.
    pub fn put_opt_i32(&mut self, v: Option<i32>) {
        match v {
            None => self.inner.u8(0),
            Some(v) => {
                self.inner.u8(1);
                self.put_i32(v);
            }
        }
    }

    /// `x`, `y`, `z` as three `f32`s.
    pub fn put_vec3(&mut self, v: Vec3) {
        for c in [v.x, v.y, v.z] {
            self.put_f32(c);
        }
    }

    /// An entity id: index, then generation.
    pub fn put_id(&mut self, id: EntityId) {
        self.put_u32(id.index);
        self.put_u32(id.generation);
    }

    /// `0`, or `1` and the id.
    pub fn put_opt_id(&mut self, id: Option<EntityId>) {
        match id {
            None => self.inner.u8(0),
            Some(id) => {
                self.inner.u8(1);
                self.put_id(id);
            }
        }
    }

    /// A [`Codec`] value.
    pub fn put<T: Codec>(&mut self, v: &T) {
        v.encode(self);
    }
}

/// A count ceiling for [`Reader::count`]: the largest count a collection may claim, the fewest
/// bytes one of its records takes, and the message for a count over the ceiling.
///
/// There is no default: the ceiling is a property of each format, picked by its owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ceiling {
    /// Largest count accepted; more is `Invalid(too_many)`.
    pub max: usize,
    /// Fewest bytes one record encodes to; a count the unread bytes cannot hold is `Truncated`.
    /// `0` checks the ceiling only.
    pub min_record_bytes: usize,
    /// The `Invalid` message for a count over `max`.
    pub too_many: &'static str,
}

/// Reads canonical field encodings from a byte slice, backed by [`DetReader`] so the crate uses
/// one little-endian byte encoding (ADR-14304).
///
/// A failed read leaves the position where the failing field started only for short input
/// ([`Reader::take`] does not advance); a value that was read but refused (a non-finite float, a bad
/// flag, a bad string) leaves the position after it, as the source reader does.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    inner: DetReader<'a>,
    version: u32,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `buf`, with format version `0`.
    pub fn new(buf: &'a [u8]) -> Self {
        Self::with_version(buf, 0)
    }

    /// A reader at the start of `buf` for format `version` (a decoder that grew fields reads it).
    pub fn with_version(buf: &'a [u8], version: u32) -> Self {
        Reader {
            inner: DetReader::from_slice_unbounded(buf),
            version,
        }
    }

    /// The format version the bytes were written in.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Bytes read so far.
    pub fn position(&self) -> usize {
        self.inner.position()
    }

    /// Bytes not read yet.
    pub fn remaining(&self) -> usize {
        self.inner.remaining()
    }

    /// `Ok` when every byte was read, else `TrailingBytes`.
    pub fn finish(&self) -> Result<(), Error> {
        self.inner.finish().map_err(|_| Error::TrailingBytes)
    }

    /// The next `n` bytes, or `Truncated` (without moving) when fewer are left.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        self.inner.raw(n).map_err(|_| Error::Truncated)
    }

    /// One byte.
    pub fn u8(&mut self) -> Result<u8, Error> {
        self.inner.u8().map_err(|_| Error::Truncated)
    }

    /// A little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, Error> {
        self.inner.u32().map_err(|_| Error::Truncated)
    }

    /// A little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, Error> {
        self.inner.u64().map_err(|_| Error::Truncated)
    }

    /// A little-endian `i32`.
    pub fn i32(&mut self) -> Result<i32, Error> {
        self.inner.i32().map_err(|_| Error::Truncated)
    }

    /// A `u64` counter; a value past `u64::MAX / 2` is `Invalid("counter exceeds safe range")`, so
    /// the counter can keep counting after a restore without wrapping.
    pub fn counter64(&mut self) -> Result<u64, Error> {
        let value = self.u64()?;
        if value > u64::MAX / 2 {
            return Err(Error::Invalid("counter exceeds safe range"));
        }
        Ok(value)
    }

    /// A `u32` counter; a value past `u32::MAX / 2` is `Invalid("counter exceeds safe range")`.
    pub fn counter32(&mut self) -> Result<u32, Error> {
        let value = self.u32()?;
        if value > u32::MAX / 2 {
            return Err(Error::Invalid("counter exceeds safe range"));
        }
        Ok(value)
    }

    /// An `f32` from its raw bits; NaN and the infinities are `Invalid("non-finite float")`.
    pub fn f32(&mut self) -> Result<f32, Error> {
        let value = self.inner.f32().map_err(|_| Error::Truncated)?;
        if !value.is_finite() {
            return Err(Error::Invalid("non-finite float"));
        }
        Ok(value)
    }

    /// A flag; any byte other than `0` and `1` is `Invalid("flag byte is not 0 or 1")`.
    pub fn flag(&mut self) -> Result<bool, Error> {
        match self.inner.bool() {
            Ok(v) => Ok(v),
            Err(DetStateError::Truncated { .. }) => Err(Error::Truncated),
            Err(_) => Err(Error::Invalid("flag byte is not 0 or 1")),
        }
    }

    /// A flag, then an `f32` when it is set.
    pub fn opt_f32(&mut self) -> Result<Option<f32>, Error> {
        if self.flag()? {
            Ok(Some(self.f32()?))
        } else {
            Ok(None)
        }
    }

    /// A flag, then an `i32` when it is set.
    pub fn opt_i32(&mut self) -> Result<Option<i32>, Error> {
        if self.flag()? {
            Ok(Some(self.i32()?))
        } else {
            Ok(None)
        }
    }

    /// A string, borrowed: its byte length, then UTF-8 (else `BadUtf8`).
    pub fn str(&mut self) -> Result<&'a str, Error> {
        let n = usize::try_from(self.u32()?).map_err(|_| Error::Truncated)?;
        let bytes = self.take(n)?;
        std::str::from_utf8(bytes).map_err(|_| Error::BadUtf8)
    }

    /// A string, owned. The length is checked against the unread bytes before any allocation.
    pub fn string(&mut self) -> Result<String, Error> {
        self.str().map(str::to_owned)
    }

    /// Three `f32`s: `x`, `y`, `z`.
    pub fn vec3(&mut self) -> Result<Vec3, Error> {
        Ok(Vec3::new(self.f32()?, self.f32()?, self.f32()?))
    }

    /// An entity id: index, then generation.
    pub fn id(&mut self) -> Result<EntityId, Error> {
        Ok(EntityId {
            index: self.u32()?,
            generation: self.u32()?,
        })
    }

    /// A flag, then an id when it is set.
    pub fn opt_id(&mut self) -> Result<Option<EntityId>, Error> {
        if self.flag()? {
            Ok(Some(self.id()?))
        } else {
            Ok(None)
        }
    }

    /// An id that must sort after `last` (then stored in `last`); an id at or before it is
    /// `Invalid(what)`. Reading a keyed collection through this gives it one byte order.
    pub fn next_id(&mut self, last: &mut Option<EntityId>, what: &'static str) -> Result<EntityId, Error> {
        let id = self.id()?;
        if last.is_some_and(|l| l >= id) {
            return Err(Error::Invalid(what));
        }
        *last = Some(id);
        Ok(id)
    }

    /// A collection count: over `max` is `Invalid(too_many)`; more records than the unread bytes can
    /// hold at `min_record_bytes` each is `Truncated`. Both are checked before the caller allocates,
    /// so the count can size a `Vec` safely. A `min_record_bytes` of `0` checks the ceiling only.
    pub fn bounded_count(
        &mut self,
        max: usize,
        min_record_bytes: usize,
        too_many: &'static str,
    ) -> Result<usize, Error> {
        let count = usize::try_from(self.u32()?).map_err(|_| Error::Invalid(too_many))?;
        if count > max {
            return Err(Error::Invalid(too_many));
        }
        if min_record_bytes > 0 && count > self.remaining() / min_record_bytes {
            return Err(Error::Truncated);
        }
        Ok(count)
    }

    /// [`Reader::bounded_count`] with a [`Ceiling`].
    pub fn count(&mut self, ceiling: Ceiling) -> Result<usize, Error> {
        self.bounded_count(ceiling.max, ceiling.min_record_bytes, ceiling.too_many)
    }

    /// A [`Codec`] value.
    pub fn get<T: Codec>(&mut self) -> Result<T, Error> {
        T::decode(self)
    }
}

/// One part of an encoding: what it holds and the byte range it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part<K> {
    /// What the bytes hold, in the owner's terms.
    pub kind: K,
    /// The bytes, as offsets into the encoding.
    pub range: Range<usize>,
}

/// The parts of one encoding, in byte order, and its total length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout<K> {
    /// Every part in byte order.
    pub parts: Vec<Part<K>>,
    /// Bytes in the encoding.
    pub len: usize,
}

impl<K> Layout<K> {
    /// Whether the parts cover `0..len` with no gap and no overlap.
    pub fn is_partition(&self) -> bool {
        let mut at = 0;
        for part in &self.parts {
            if part.range.start != at || part.range.end < part.range.start {
                return false;
            }
            at = part.range.end;
        }
        at == self.len
    }

    /// The parts whose bytes differ between two encodings with this layout (`self` describes
    /// `a`, `other` describes `b`), compared by position in the layout. Parts past the shorter
    /// layout are reported from the longer one.
    pub fn changed<'s>(&'s self, a: &[u8], other: &'s Layout<K>, b: &[u8]) -> Vec<&'s K> {
        let mut out = Vec::new();
        let n = self.parts.len().max(other.parts.len());
        for i in 0..n {
            match (self.parts.get(i), other.parts.get(i)) {
                (Some(x), Some(y)) => {
                    if a.get(x.range.clone()) != b.get(y.range.clone()) {
                        out.push(&x.kind);
                    }
                }
                (Some(x), None) => out.push(&x.kind),
                (None, Some(y)) => out.push(&y.kind),
                (None, None) => {}
            }
        }
        out
    }
}

/// Records [`Part`]s while an encoder writes: [`Marks::cut`] closes the part that ends at the
/// writer's current length. Switched off, it only tracks the offset, so an encoder can always mark
/// and the plain encode path pays no allocation.
#[derive(Clone, Debug)]
pub struct Marks<K> {
    parts: Option<Vec<Part<K>>>,
    from: usize,
}

impl<K> Marks<K> {
    /// Marks that record nothing.
    pub fn off() -> Self {
        Marks { parts: None, from: 0 }
    }

    /// Marks that record every part.
    pub fn on() -> Self {
        Marks {
            parts: Some(Vec::new()),
            from: 0,
        }
    }

    /// Close the part from the previous cut (or the start) to the writer's current length.
    pub fn cut(&mut self, w: &Writer, kind: K) {
        let to = w.len();
        if let Some(parts) = &mut self.parts {
            parts.push(Part {
                kind,
                range: self.from..to,
            });
        }
        self.from = to;
    }

    /// The recorded parts as a layout of an encoding `len` bytes long (empty when off).
    pub fn into_layout(self, len: usize) -> Layout<K> {
        Layout {
            parts: self.parts.unwrap_or_default(),
            len,
        }
    }
}

/// The error a decode-then-re-encode mismatch reports.
pub const NOT_CANONICAL: &str = "snapshot is not in the current canonical encoding";

/// Decode `bytes` (format `version`), refuse trailing bytes, re-encode, and require the same
/// bytes; a mismatch is `Invalid(NOT_CANONICAL)`. A decoder that tolerates two forms of one value
/// cannot then admit the form the encoder does not write, so equal states have equal bytes.
pub fn decode_canonical<T>(
    bytes: &[u8],
    version: u32,
    decode: impl FnOnce(&mut Reader<'_>) -> Result<T, Error>,
    encode: impl FnOnce(&T, &mut Writer),
) -> Result<T, Error> {
    let _span = tracing::trace_span!("snap_decode_canonical", len = bytes.len()).entered();
    let mut r = Reader::with_version(bytes, version);
    let value = decode(&mut r)?;
    r.finish()?;
    let mut w = Writer::with_capacity(bytes.len());
    encode(&value, &mut w);
    if w.finish()? != bytes {
        return Err(Error::Invalid(NOT_CANONICAL));
    }
    Ok(value)
}

/// [`decode_canonical`] with [`Marks`]: the re-encode records the layout of `bytes`.
pub fn decode_with_layout<T, K>(
    bytes: &[u8],
    version: u32,
    decode: impl FnOnce(&mut Reader<'_>) -> Result<T, Error>,
    encode_marked: impl FnOnce(&T, &mut Writer, &mut Marks<K>),
) -> Result<(T, Layout<K>), Error> {
    let mut r = Reader::with_version(bytes, version);
    let value = decode(&mut r)?;
    r.finish()?;
    let mut w = Writer::with_capacity(bytes.len());
    let mut marks = Marks::on();
    encode_marked(&value, &mut w, &mut marks);
    let out = w.finish()?;
    if out != bytes {
        return Err(Error::Invalid(NOT_CANONICAL));
    }
    Ok((value, marks.into_layout(out.len())))
}

/// Write a [`Codec`] value into a `DetState` as one length-prefixed blob. A codec error is
/// recorded on the `DetWriter` (its `into_bytes` returns it as `bad_value`).
pub fn put_det<T: Codec>(w: &mut DetWriter, value: &T) {
    let mut sw = Writer::new();
    value.encode(&mut sw);
    match sw.finish() {
        Ok(bytes) => w.bytes(&bytes),
        Err(e) => w.fail(e.into()),
    }
}

/// Read a blob written by [`put_det`] and decode it with the canonical check, for format
/// `version`.
pub fn take_det<T: Codec>(r: &mut DetReader<'_>, version: u32) -> Result<T, DetStateError> {
    let bytes = r.bytes()?;
    decode_canonical(bytes, version, T::decode, T::encode).map_err(DetStateError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value whose decoder also accepts a non-canonical form: any nonzero byte reads as `true`.
    #[derive(Debug, PartialEq)]
    struct Lenient(bool);

    impl Codec for Lenient {
        fn encode(&self, w: &mut Writer) {
            w.put_flag(self.0);
        }
        fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
            Ok(Lenient(r.u8()? != 0))
        }
    }

    #[test]
    fn canonical_decode_refuses_the_form_the_encoder_does_not_write() {
        assert_eq!(
            decode_canonical(&[1], 0, Lenient::decode, Lenient::encode),
            Ok(Lenient(true))
        );
        assert_eq!(
            decode_canonical(&[2], 0, Lenient::decode, Lenient::encode),
            Err(Error::Invalid(NOT_CANONICAL))
        );
        assert_eq!(
            decode_canonical(&[1, 0], 0, Lenient::decode, Lenient::encode),
            Err(Error::TrailingBytes)
        );
        assert_eq!(
            decode_canonical(&[], 0, Lenient::decode, Lenient::encode),
            Err(Error::Truncated)
        );
    }

    #[test]
    fn writer_keeps_the_first_error_and_reports_it_on_finish() {
        let mut w = Writer::new();
        w.put_u8(1);
        w.fail(Error::Invalid("first"));
        w.fail(Error::Invalid("second"));
        assert_eq!(w.as_bytes(), &[1]);
        assert_eq!(w.finish(), Err(Error::Invalid("first")));
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_length_over_u32_is_an_error_not_a_panic() {
        let mut w = Writer::new();
        w.put_len(usize::try_from(u64::from(u32::MAX) + 1).unwrap_or(usize::MAX));
        assert!(w.is_empty());
        assert_eq!(w.finish(), Err(Error::Invalid("length exceeds u32")));
    }

    #[test]
    fn a_short_read_does_not_move_the_reader() {
        let mut r = Reader::new(&[1, 2, 3]);
        assert_eq!(r.u32(), Err(Error::Truncated));
        assert_eq!(r.position(), 0);
        assert_eq!(r.take(usize::MAX), Err(Error::Truncated));
        assert_eq!(r.u8(), Ok(1));
        assert_eq!(r.remaining(), 2);
        assert_eq!(r.finish(), Err(Error::TrailingBytes));
    }

    #[test]
    fn counts_are_checked_before_allocation() {
        let mut w = Writer::new();
        w.put_u32(3);
        w.put_raw(&[0; 8]);
        let bytes = w.finish().unwrap_or_default();
        let c = Ceiling {
            max: 3,
            min_record_bytes: 4,
            too_many: "too many",
        };
        assert_eq!(Reader::new(&bytes).count(c), Err(Error::Truncated));
        assert_eq!(
            Reader::new(&bytes).count(Ceiling { max: 2, ..c }),
            Err(Error::Invalid("too many"))
        );
        assert_eq!(
            Reader::new(&bytes).count(Ceiling {
                min_record_bytes: 2,
                ..c
            }),
            Ok(3)
        );
        assert_eq!(
            Reader::new(&bytes).count(Ceiling {
                min_record_bytes: 0,
                ..c
            }),
            Ok(3)
        );
    }

    #[test]
    fn marks_partition_the_encoding_and_cost_nothing_when_off() {
        let mut w = Writer::new();
        let mut marks = Marks::on();
        w.put_u32(1);
        marks.cut(&w, "head");
        marks.cut(&w, "empty");
        w.put_str("abc");
        marks.cut(&w, "name");
        let layout = marks.into_layout(w.len());
        assert!(layout.is_partition());
        assert_eq!(layout.parts.len(), 3);
        assert_eq!(layout.parts[2].range, 4..11);

        let mut off = Marks::off();
        off.cut(&w, "all");
        assert!(off.into_layout(w.len()).parts.is_empty());
    }

    #[test]
    fn layout_reports_the_parts_that_changed() {
        let encode = |name: &str| {
            let mut w = Writer::new();
            let mut marks = Marks::on();
            w.put_u32(9);
            marks.cut(&w, "head");
            w.put_str(name);
            marks.cut(&w, "name");
            let len = w.len();
            (w.finish().unwrap_or_default(), marks.into_layout(len))
        };
        let (a, la) = encode("ab");
        let (b, lb) = encode("ac");
        assert_eq!(la.changed(&a, &lb, &b), vec![&"name"]);
        assert!(la.changed(&a, &la, &a).is_empty());
    }

    #[test]
    fn error_codes_are_lowercase_ascii_digits_and_underscores() {
        for e in [
            Error::BadMagic,
            Error::UnsupportedVersion(3),
            Error::Truncated,
            Error::BadUtf8,
            Error::Invalid("x"),
            Error::TrailingBytes,
        ] {
            assert!(
                e.code()
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            );
            assert_eq!(DetStateError::from(e.clone()).code(), "bad_value");
        }
    }
}
