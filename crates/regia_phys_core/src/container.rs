// SPDX-License-Identifier: MPL-2.0
//! The versioned state container: one buffer that holds every [`DetState`] a game saves at a tick
//! (ADR-14330).
//!
//! A rollback, a resync or a desync bundle needs the solver world, the game's own state and, when the
//! game asks for it, the lag-compensation history, all from the same tick. The container puts them in
//! one buffer with one header, one checksum and one version word, and leaves each part's layout to
//! its own [`DetState`] (the solver world keeps its `phyworld` layout, ADR-14304; the container only
//! frames it).
//!
//! **Layout** (little-endian, floats as their raw IEEE bits inside each payload):
//!
//! | bytes | field |
//! |---|---|
//! | 4 | magic [`CONTAINER_MAGIC`] (`RGSC`) |
//! | 4 | container version ([`CONTAINER_VERSION`]) |
//! | 4 | the game's sim version ([`ContainerHeader::game_version`]) |
//! | 4 | flags, zero (any other value is refused) |
//! | 8 | tick |
//! | 4 | section count (at most [`MAX_SECTIONS`]) |
//! | per section | 8-byte tag, `u32` version, `u32` payload length, payload |
//! | 8 | checksum: a [`Mix`] word over every byte before it, seeded with [`CONTAINER_HASH_TAG`] |
//!
//! Section tags are unique. A typed section is a [`DetState`]: its tag is
//! [`DetState::STATE_TAG`] and its version [`DetState::STATE_VERSION`], so a section saved by another
//! layout version is refused with `bad_version` instead of being misread. Untyped game bytes go in a
//! [`GameBuffer`], whose tag and version the game picks.
//!
//! **Reused framing buffer.** [`ContainerWriter::begin`] stages in a vector the game owns and
//! keeps; after the first successful save of a given size, equally sized saves reuse its capacity.
//! A section's [`DetState::save`] may allocate its own scratch. Reading borrows the input and
//! allocates only what each section's [`DetState::load`] builds.
//!
//! **Errors, never panics.** Every read is bounds-checked against [`DetReadLimits`] and reports a
//! [`DetStateError`] with its stable code: `bad_tag` (wrong magic), `bad_version` (another container
//! or section version), `bad_hash` (a damaged buffer), `truncated`, `length_limit`, `trailing_bytes`
//! or `bad_value` (non-zero flags, a duplicate tag, a missing required section). The fuzz target
//! `phys_state_container` feeds it arbitrary bytes.
//!
//! **Hashing.** The container is a transport, not a [`crate::hash::StateHash`]: each state hashes its
//! own live value (`World`'s hash folds canonical floats, a container's bytes hold raw ones).
//! [`GameBuffer`] implements `StateHash` so a game's opaque bytes fold into the game's state hash with
//! the rest.
//!
//! ```
//! use regia_phys_core::container::{Container, ContainerHeader, ContainerWriter, GameBuffer};
//! use regia_phys_core::state::DetReadLimits;
//! use regia_phys_core::{World, WorldDef};
//!
//! let world = World::new(WorldDef::default());
//! let mut game = GameBuffer::new(*b"scores\0\0", 1);
//! game.write(|w| {
//!     w.u32(7);
//!     w.f32(-0.0);
//! })
//! .unwrap();
//!
//! let mut buf = Vec::new(); // kept by the game and reused every tick
//! let mut c = ContainerWriter::begin(&mut buf, ContainerHeader { game_version: 3, tick: 120 });
//! c.state(&world);
//! c.game_buffer(&game);
//! c.finish().unwrap();
//!
//! let open = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
//! assert_eq!(open.header().tick, 120);
//! let back: World = open.require().unwrap();
//! assert_eq!(back.step_count(), world.step_count());
//! let scores = open.game_buffer(*b"scores\0\0").unwrap().unwrap();
//! let (n, z) = scores.read(DetReadLimits::DEFAULT, |r| Ok((r.u32()?, r.f32()?))).unwrap();
//! assert_eq!((n, z.to_bits()), (7, (-0.0f32).to_bits()));
//! ```

use crate::hash::{Mix, StateHash};
use crate::state::{DetReadLimits, DetReader, DetState, DetStateError, DetWriter};

/// The first four bytes of every container.
pub const CONTAINER_MAGIC: [u8; 4] = *b"RGSC";

/// The container layout version this build writes and reads. A change to the header, the section
/// framing or the checksum bumps it; a section's own layout is versioned by its section version.
pub const CONTAINER_VERSION: u32 = 1;

/// Header bytes: magic, container version, game version, flags, tick and section count.
pub const CONTAINER_HEADER_LEN: usize = 28;

/// Bytes in front of each section's payload: tag, version and length.
pub const SECTION_HEADER_LEN: usize = 16;

/// The trailing checksum's size.
pub const CONTAINER_TRAILER_LEN: usize = 8;

/// The most sections one container holds. More is `length_limit`.
pub const MAX_SECTIONS: u32 = 256;

/// The seed of the checksum [`Mix`].
pub const CONTAINER_HASH_TAG: u64 = u64::from_le_bytes(*b"RGSCSUM1");

/// The ordered byte layout of the container framing for the frozen-format hash registry.
/// Section payloads retain their own independent tags and versions.
pub fn container_schema_fingerprint() -> String {
    format!(
        "le;magic=RGSC;version=u32:{};game_version=u32;flags=u32:0;tick=u64;sections=u32:max{};section=[tag:u8x8,version:u32,bytes:u32,payload:u8xbytes];trailer=Mix(RGSCSUM1,all_previous_bytes):u64",
        CONTAINER_VERSION, MAX_SECTIONS
    )
}

/// Byte offset of the section count in the header.
const COUNT_AT: usize = 24;

/// What a container says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContainerHeader {
    /// The game's sim version: a game bumps it when any part of what it saves changes meaning, and
    /// checks it with [`Container::expect_game_version`].
    pub game_version: u32,
    /// The tick the states were saved at.
    pub tick: u64,
}

/// What [`ContainerWriter::finish`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerInfo {
    /// Total bytes, header and checksum included.
    pub bytes: usize,
    /// Sections written.
    pub sections: u32,
    /// The checksum word at the end.
    pub checksum: u64,
}

/// Writes one container into a vector the caller owns.
///
/// Errors (a duplicate tag, too many sections, a payload over `u32::MAX` bytes, a state's own write
/// error) are kept and returned by [`ContainerWriter::finish`]; the section calls never fail on the
/// spot. A failed or abandoned writer preserves the previous bytes and keeps the capacity.
#[derive(Debug)]
pub struct ContainerWriter<'a> {
    out: &'a mut Vec<u8>,
    w: DetWriter,
    count: u32,
}

impl<'a> ContainerWriter<'a> {
    /// Stage a container in `out`, preserving its previous bytes until a successful finish.
    pub fn begin(out: &'a mut Vec<u8>, header: ContainerHeader) -> Self {
        let _span = tracing::trace_span!("container_begin").entered();
        let mut w = DetWriter::replacement(std::mem::take(out));
        w.raw(&CONTAINER_MAGIC);
        w.u32(CONTAINER_VERSION);
        w.u32(header.game_version);
        w.u32(0);
        w.u64(header.tick);
        w.u32(0);
        Self { out, w, count: 0 }
    }

    /// Sections written so far.
    pub const fn sections(&self) -> u32 {
        self.count
    }

    /// Bytes written so far (the checksum is added by [`ContainerWriter::finish`]).
    pub fn written(&self) -> usize {
        self.w.written()
    }

    /// Whether a section tagged `tag` is already in the buffer.
    pub fn contains(&self, tag: [u8; 8]) -> bool {
        let bytes = self.w.as_bytes();
        let mut at = CONTAINER_HEADER_LEN;
        for _ in 0..self.count {
            let Some(head) = bytes.get(at..at + SECTION_HEADER_LEN) else {
                return false;
            };
            if head[..8] == tag {
                return true;
            }
            let len = u32::from_le_bytes([head[12], head[13], head[14], head[15]]) as usize;
            at += SECTION_HEADER_LEN + len;
        }
        false
    }

    /// A section written by `write`, tagged `tag` at layout `version`.
    pub fn with(&mut self, tag: [u8; 8], version: u32, write: impl FnOnce(&mut DetWriter)) {
        if self.count >= MAX_SECTIONS {
            self.w.fail(DetStateError::LengthLimit {
                len: u64::from(self.count) + 1,
                limit: u64::from(MAX_SECTIONS),
            });
            return;
        }
        if self.contains(tag) {
            self.w.fail(DetStateError::bad_value(format_args!(
                "duplicate container section {}",
                tag_text(tag)
            )));
            return;
        }
        self.w.raw(&tag);
        self.w.u32(version);
        let len_at = self.w.written();
        self.w.u32(0);
        let start = self.w.written();
        write(&mut self.w);
        let len = self.w.written() - start;
        match u32::try_from(len) {
            Ok(len) => self.w.patch_u32(len_at, len),
            Err(_) => self.w.fail(DetStateError::LengthLimit {
                len: len as u64,
                limit: u64::from(u32::MAX),
            }),
        }
        self.count += 1;
    }

    /// A typed section: `state`'s [`DetState::save`] under its tag and version.
    pub fn state<S: DetState>(&mut self, state: &S) {
        self.with(S::STATE_TAG, S::STATE_VERSION, |w| state.save(w));
    }

    /// A section of raw `payload` bytes.
    pub fn bytes(&mut self, tag: [u8; 8], version: u32, payload: &[u8]) {
        self.with(tag, version, |w| w.raw(payload));
    }

    /// A [`GameBuffer`]'s bytes under its own tag and version.
    pub fn game_buffer(&mut self, buffer: &GameBuffer) {
        self.bytes(buffer.tag, buffer.version, &buffer.bytes);
    }

    /// Write the section count and checksum, then replace the previous bytes on success.
    /// On error the previous container is kept, together with the vector capacity.
    pub fn finish(mut self) -> Result<ContainerInfo, DetStateError> {
        let _span = tracing::trace_span!("container_finish").entered();
        let count = self.count;
        self.w.patch_u32(COUNT_AT, count);
        let checksum = checksum(self.w.as_bytes());
        self.w.u64(checksum);
        let (buf, error) = std::mem::take(&mut self.w).finish_replacement(true);
        match error {
            Some(error) => {
                *self.out = buf;
                Err(error)
            }
            None => {
                let bytes = buf.len();
                *self.out = buf;
                Ok(ContainerInfo {
                    bytes,
                    sections: count,
                    checksum,
                })
            }
        }
    }
}

impl Drop for ContainerWriter<'_> {
    /// An abandoned writer restores the committed prefix and keeps the capacity.
    fn drop(&mut self) {
        let (buf, _) = std::mem::take(&mut self.w).finish_replacement(false);
        if buf.capacity() > 0 && self.out.capacity() == 0 {
            *self.out = buf;
        }
    }
}

/// The checksum of `bytes`.
fn checksum(bytes: &[u8]) -> u64 {
    let mut mix = Mix::new(CONTAINER_HASH_TAG);
    mix.bytes(bytes);
    mix.finish()
}

/// Printable form of a section tag for error text: ASCII graphics kept, other bytes as `\xNN`.
fn tag_text(tag: [u8; 8]) -> String {
    let mut out = String::new();
    for b in tag {
        if b.is_ascii_graphic() {
            out.push(char::from(b));
        } else if b != 0 {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// One section of an opened container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section<'a> {
    /// The section's tag.
    pub tag: [u8; 8],
    /// The layout version its writer used.
    pub version: u32,
    /// The payload bytes.
    pub payload: &'a [u8],
}

/// An opened, validated container borrowing its bytes.
#[derive(Debug, Clone, Copy)]
pub struct Container<'a> {
    header: ContainerHeader,
    sections: &'a [u8],
    count: u32,
    limits: DetReadLimits,
}

impl<'a> Container<'a> {
    /// Open and fully validate `bytes`: magic, versions, flags, checksum, every section's bounds,
    /// unique tags and no trailing bytes. Section payloads are not decoded until asked for.
    pub fn open(bytes: &'a [u8], limits: DetReadLimits) -> Result<Self, DetStateError> {
        Self::parse(bytes, limits, true)
    }

    /// [`Container::open`] without the checksum, for buffers that never left this process (a
    /// rollback ring). Every bound is still checked, so hostile bytes still give an error, never a
    /// panic; a flipped bit inside a payload is caught only by that payload's own checks.
    pub fn open_trusted(bytes: &'a [u8], limits: DetReadLimits) -> Result<Self, DetStateError> {
        Self::parse(bytes, limits, false)
    }

    fn parse(bytes: &'a [u8], limits: DetReadLimits, verify: bool) -> Result<Self, DetStateError> {
        let _span = tracing::trace_span!("container_open", bytes = bytes.len()).entered();
        let mut r = DetReader::new(bytes, limits)?;
        let magic: [u8; 4] = r.array()?;
        if magic != CONTAINER_MAGIC {
            let mut found = [0u8; 8];
            found[..4].copy_from_slice(&magic);
            let mut expected = [0u8; 8];
            expected[..4].copy_from_slice(&CONTAINER_MAGIC);
            return Err(DetStateError::BadTag { found, expected });
        }
        let version = r.u32()?;
        if version != CONTAINER_VERSION {
            return Err(DetStateError::BadVersion {
                found: version,
                expected: CONTAINER_VERSION,
            });
        }
        let game_version = r.u32()?;
        let flags = r.u32()?;
        if flags != 0 {
            return Err(DetStateError::bad_value(format_args!(
                "container flags {flags:#x}, expected 0"
            )));
        }
        let tick = r.u64()?;
        let count = r.u32()?;
        let ceiling = MAX_SECTIONS.min(limits.max_len);
        if count > ceiling {
            return Err(DetStateError::LengthLimit {
                len: u64::from(count),
                limit: u64::from(ceiling),
            });
        }
        if bytes.len() < CONTAINER_HEADER_LEN + CONTAINER_TRAILER_LEN {
            return Err(DetStateError::Truncated {
                offset: bytes.len(),
                needed: CONTAINER_HEADER_LEN + CONTAINER_TRAILER_LEN - bytes.len(),
            });
        }
        let body_end = bytes.len() - CONTAINER_TRAILER_LEN;
        if verify {
            let mut tail = [0u8; 8];
            tail.copy_from_slice(&bytes[body_end..]);
            let found = u64::from_le_bytes(tail);
            let expected = checksum(&bytes[..body_end]);
            if found != expected {
                return Err(DetStateError::BadHash { found, expected });
            }
        }
        let sections = &bytes[CONTAINER_HEADER_LEN..body_end];
        let mut s = DetReader::new(sections, limits)?;
        for i in 0..count {
            let tag: [u8; 8] = s.array()?;
            let _version = s.u32()?;
            let len = s.u32()? as usize;
            s.raw(len)?;
            if (Sections {
                rest: sections,
                left: i,
            })
            .any(|prev| prev.tag == tag)
            {
                return Err(DetStateError::bad_value(format_args!(
                    "duplicate container section {}",
                    tag_text(tag)
                )));
            }
        }
        s.finish()?;
        Ok(Self {
            header: ContainerHeader { game_version, tick },
            sections,
            count,
            limits,
        })
    }

    /// The header.
    pub const fn header(&self) -> ContainerHeader {
        self.header
    }

    /// The limits section reads use.
    pub const fn limits(&self) -> DetReadLimits {
        self.limits
    }

    /// `bad_version` unless the container was saved by game sim version `expected`.
    pub const fn expect_game_version(&self, expected: u32) -> Result<(), DetStateError> {
        if self.header.game_version == expected {
            Ok(())
        } else {
            Err(DetStateError::BadVersion {
                found: self.header.game_version,
                expected,
            })
        }
    }

    /// The number of sections.
    pub const fn len(&self) -> usize {
        self.count as usize
    }

    /// Whether the container holds no section.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The sections in written order.
    pub fn sections(&self) -> Sections<'a> {
        Sections {
            rest: self.sections,
            left: self.count,
        }
    }

    /// The section tagged `tag`, if present.
    pub fn section(&self, tag: [u8; 8]) -> Option<Section<'a>> {
        self.sections().find(|s| s.tag == tag)
    }

    /// The `S` section decoded, `Ok(None)` when absent. Another version is `bad_version`; a payload
    /// `S::load` does not consume exactly is `trailing_bytes`.
    pub fn state<S: DetState>(&self) -> Result<Option<S>, DetStateError> {
        let Some(section) = self.section(S::STATE_TAG) else {
            return Ok(None);
        };
        if section.version != S::STATE_VERSION {
            return Err(DetStateError::BadVersion {
                found: section.version,
                expected: S::STATE_VERSION,
            });
        }
        let mut r = DetReader::new(section.payload, self.limits)?;
        let state = S::load(&mut r)?;
        r.finish()?;
        Ok(Some(state))
    }

    /// The `S` section decoded; absent is `bad_value` naming the tag.
    pub fn require<S: DetState>(&self) -> Result<S, DetStateError> {
        self.state()?.ok_or_else(|| {
            DetStateError::bad_value(format_args!(
                "missing container section {}",
                tag_text(S::STATE_TAG)
            ))
        })
    }

    /// The game buffer tagged `tag` as a new [`GameBuffer`], `Ok(None)` when absent.
    pub fn game_buffer(&self, tag: [u8; 8]) -> Result<Option<GameBuffer>, DetStateError> {
        let mut out = GameBuffer::new(tag, 0);
        Ok(self.game_buffer_into(&mut out)?.then_some(out))
    }

    /// Copy the section tagged `buffer.tag` into `buffer` (reusing its capacity) and set its version.
    /// `Ok(false)` and `buffer` unchanged when absent.
    pub fn game_buffer_into(&self, buffer: &mut GameBuffer) -> Result<bool, DetStateError> {
        let Some(section) = self.section(buffer.tag) else {
            return Ok(false);
        };
        let max = self.limits.max_bytes;
        if section.payload.len() > max {
            return Err(DetStateError::LengthLimit {
                len: section.payload.len() as u64,
                limit: max as u64,
            });
        }
        buffer.version = section.version;
        buffer.bytes.clear();
        buffer.bytes.extend_from_slice(section.payload);
        Ok(true)
    }
}

/// The sections of a validated container, in written order.
#[derive(Debug, Clone)]
pub struct Sections<'a> {
    rest: &'a [u8],
    left: u32,
}

impl<'a> Iterator for Sections<'a> {
    type Item = Section<'a>;

    fn next(&mut self) -> Option<Section<'a>> {
        if self.left == 0 {
            return None;
        }
        let head = self.rest.get(..SECTION_HEADER_LEN)?;
        let mut tag = [0u8; 8];
        tag.copy_from_slice(&head[..8]);
        let version = u32::from_le_bytes([head[8], head[9], head[10], head[11]]);
        let len = u32::from_le_bytes([head[12], head[13], head[14], head[15]]) as usize;
        let payload = self.rest.get(SECTION_HEADER_LEN..SECTION_HEADER_LEN + len)?;
        self.rest = &self.rest[SECTION_HEADER_LEN + len..];
        self.left -= 1;
        Some(Section {
            tag,
            version,
            payload,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.left as usize))
    }
}

/// A game-owned byte buffer saved as one container section and folded into the game's state hash.
///
/// For game state that has no [`DetState`] type of its own (a scripting VM's heap, a scoreboard). The
/// game picks the tag and the version; [`GameBuffer::write`] and [`GameBuffer::read`] give it the same
/// little-endian codec as every other state. Its [`StateHash`] folds the tag, the version and the raw
/// bytes, so two peers with different bytes disagree: store floats by canonical bits
/// ([`crate::hash::canonical_f32_bits`]) if `-0.0` and `+0.0` must hash alike.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GameBuffer {
    /// The section tag.
    pub tag: [u8; 8],
    /// The game's layout version for these bytes.
    pub version: u32,
    /// The bytes.
    pub bytes: Vec<u8>,
}

impl GameBuffer {
    /// An empty buffer.
    pub const fn new(tag: [u8; 8], version: u32) -> Self {
        Self {
            tag,
            version,
            bytes: Vec::new(),
        }
    }

    /// Replace the bytes with what `write` writes, reusing the capacity. On a write error the
    /// previous bytes are kept. A successful write retains room for the next equal-sized write.
    pub fn write(&mut self, write: impl FnOnce(&mut DetWriter)) -> Result<(), DetStateError> {
        let _span = tracing::trace_span!("game_buffer_write", bytes = self.bytes.len()).entered();
        let mut w = DetWriter::replacement(std::mem::take(&mut self.bytes));
        write(&mut w);
        let (buf, error) = w.finish_replacement(true);
        self.bytes = buf;
        error.map_or(Ok(()), Err)
    }

    /// Read the bytes with `read`, which must consume all of them (else `trailing_bytes`).
    pub fn read<T>(
        &self,
        limits: DetReadLimits,
        read: impl FnOnce(&mut DetReader<'_>) -> Result<T, DetStateError>,
    ) -> Result<T, DetStateError> {
        let mut r = DetReader::new(&self.bytes, limits)?;
        let out = read(&mut r)?;
        r.finish()?;
        Ok(out)
    }
}

impl StateHash for GameBuffer {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { tag, version, bytes } = self;
        mix.u64(u64::from_le_bytes(*tag));
        mix.u64(u64::from(*version));
        mix.bytes(bytes);
    }
}

#[cfg(test)]
mod tests;
