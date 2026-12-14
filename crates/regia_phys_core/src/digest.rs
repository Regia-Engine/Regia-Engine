// SPDX-License-Identifier: MPL-2.0
//! The world digest hook: an optional, game-defined FNV-1a digest over entity fields in id order
//! (ADR-14330).
//!
//! Some games compare a short digest of the fields they care about (positions, health, ammo) between
//! peers or against a recorded run, in a byte layout they fix themselves. The engine keeps no list of
//! game fields: the game registers one writer callback ([`DigestHook::register`]) that feeds an
//! entity's fields into a [`DigestWriter`], and [`DigestHook::digest`] calls it for every entity in
//! strictly ascending id order and returns the 64-bit FNV-1a of the bytes.
//!
//! - **Bytes.** Every value is fed little-endian at its own width; an `f32` as its canonical bits
//!   ([`crate::hash::canonical_f32_bits`]: `-0.0` as `+0.0`, every NaN as `0x7fc0_0000`) under the
//!   default [`FloatRule::Canonical`], so peers that differ only in a zero sign or a NaN payload agree.
//!   Before each entity's fields its id is fed as a `u64` (or `u32`, or not at all:
//!   [`DigestSettings::ids`]). The offset basis is a setting, default the FNV-1a 64 basis.
//! - **Not the state hash.** The digest is a second, game-facing view. It is not
//!   [`crate::hash::StateHash`], it is never saved, and nothing in the engine reads it.
//! - **Free when unused.** With no writer registered, [`DigestHook::digest`] returns `Ok(None)`
//!   without touching the id iterator.
//! - **Per system.** The word fits a `regia_detsim::hash::Systems` slot (`Systems::set(&mut hashes,
//!   "digest", word)`), so it shows in the per-system desync ring next to the state hash words.
//!
//! ```
//! use regia_phys_core::digest::{DigestHook, DigestSettings};
//!
//! struct Unit { hp: u16, x: f32 }
//! let units = [Unit { hp: 100, x: -0.0 }, Unit { hp: 80, x: 2.5 }];
//!
//! let mut hook: DigestHook<[Unit]> = DigestHook::new(DigestSettings::default());
//! assert_eq!(hook.digest(&units[..], 0..2u64).unwrap(), None); // nothing registered: no work
//!
//! hook.register(|id, units: &[Unit], w| {
//!     let u = &units[id as usize];
//!     w.u16(u.hp);
//!     w.f32(u.x);
//! });
//! let a = hook.digest(&units[..], 0..2u64).unwrap().unwrap();
//! let b = hook.digest(&[Unit { hp: 100, x: 0.0 }, Unit { hp: 80, x: 2.5 }][..], 0..2u64).unwrap().unwrap();
//! assert_eq!(a, b, "-0.0 and +0.0 digest alike");
//! ```

use std::fmt;

use crate::hash::{FloatRule, canonical_f32_bits, canonical_f64_bits};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::snap::{FNV_OFFSET, FNV_PRIME};
use crate::world::World;

/// How each entity's id is fed before its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DigestIds {
    /// Eight bytes, little-endian.
    #[default]
    U64,
    /// Four bytes, little-endian; an id over `u32::MAX` is `id_too_wide`.
    U32,
    /// Not fed (the writer feeds whatever identifies the entity).
    Omit,
}

/// Digest settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestSettings {
    /// The FNV-1a starting value. Default [`FNV_OFFSET`].
    pub offset_basis: u64,
    /// How floats are fed. Default [`FloatRule::Canonical`].
    pub float_rule: FloatRule,
    /// How ids are fed. Default [`DigestIds::U64`].
    pub ids: DigestIds,
}

impl Default for DigestSettings {
    fn default() -> Self {
        Self {
            offset_basis: FNV_OFFSET,
            float_rule: FloatRule::Canonical,
            ids: DigestIds::U64,
        }
    }
}

/// Why a digest failed. Each variant has a stable code ([`DigestError::code`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestError {
    /// An id was not greater than the one before. Code `unordered_ids`.
    UnorderedIds {
        /// The id before.
        previous: u64,
        /// The id that broke the order.
        id: u64,
    },
    /// An id does not fit the `u32` id width. Code `id_too_wide`.
    IdTooWide {
        /// The id.
        id: u64,
    },
}

impl DigestError {
    /// Stable lowercase code: `unordered_ids` or `id_too_wide`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnorderedIds { .. } => "unordered_ids",
            Self::IdTooWide { .. } => "id_too_wide",
        }
    }
}

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnorderedIds { previous, id } => {
                write!(
                    f,
                    "unordered_ids: id {id} follows {previous}; ids must strictly ascend"
                )
            }
            Self::IdTooWide { id } => write!(f, "id_too_wide: id {id} does not fit 32 bits"),
        }
    }
}

impl std::error::Error for DigestError {}

/// FNV-1a 64 over the bytes fed to it.
#[derive(Debug, Clone)]
pub struct DigestWriter {
    hash: u64,
    rule: FloatRule,
}

impl DigestWriter {
    /// A writer starting at `offset_basis`, feeding floats under `rule`.
    pub const fn new(offset_basis: u64, rule: FloatRule) -> Self {
        Self {
            hash: offset_basis,
            rule,
        }
    }

    /// Feed bytes as they are.
    #[inline]
    pub fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash ^= u64::from(b);
            self.hash = self.hash.wrapping_mul(FNV_PRIME);
        }
    }

    /// One byte.
    pub fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }
    /// Two bytes, little-endian.
    pub fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }
    /// Four bytes, little-endian.
    pub fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    /// Eight bytes, little-endian.
    pub fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    /// Four bytes, little-endian two's complement.
    pub fn i32(&mut self, v: i32) {
        self.bytes(&v.to_le_bytes());
    }
    /// Eight bytes, little-endian two's complement.
    pub fn i64(&mut self, v: i64) {
        self.bytes(&v.to_le_bytes());
    }
    /// One byte, 0 or 1.
    pub fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    /// The `f32`'s four bytes under the float rule.
    pub fn f32(&mut self, v: f32) {
        let bits = match self.rule {
            FloatRule::Canonical => canonical_f32_bits(v),
            FloatRule::Raw => v.to_bits(),
        };
        self.u32(bits);
    }
    /// The `f64`'s eight bytes under the float rule.
    pub fn f64(&mut self, v: f64) {
        let bits = match self.rule {
            FloatRule::Canonical => canonical_f64_bits(v),
            FloatRule::Raw => v.to_bits(),
        };
        self.u64(bits);
    }
    /// `x`, `y`, `z` as `f32`.
    pub fn vec3(&mut self, v: Vec3) {
        self.f32(v.x);
        self.f32(v.y);
        self.f32(v.z);
    }
    /// The vector part, then the scalar, as `f32`.
    pub fn quat(&mut self, q: Quaternion) {
        self.vec3(q.v);
        self.f32(q.s);
    }
    /// The translation, then the rotation.
    pub fn transform(&mut self, t: Transform) {
        self.vec3(t.p);
        self.quat(t.q);
    }

    /// The digest of everything fed so far.
    pub const fn finish(&self) -> u64 {
        self.hash
    }
}

/// The registered writer: entity id, the game's context, the writer.
pub type DigestFn<C> = Box<dyn Fn(u64, &C, &mut DigestWriter)>;

/// The optional digest writer and its settings. See the [module docs](self).
pub struct DigestHook<C: ?Sized> {
    settings: DigestSettings,
    writer: Option<DigestFn<C>>,
}

impl<C: ?Sized> fmt::Debug for DigestHook<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DigestHook")
            .field("settings", &self.settings)
            .field("registered", &self.writer.is_some())
            .finish()
    }
}

impl<C: ?Sized> Default for DigestHook<C> {
    fn default() -> Self {
        Self::new(DigestSettings::default())
    }
}

impl<C: ?Sized> DigestHook<C> {
    /// A hook with no writer.
    pub const fn new(settings: DigestSettings) -> Self {
        Self {
            settings,
            writer: None,
        }
    }

    /// The settings.
    pub const fn settings(&self) -> DigestSettings {
        self.settings
    }

    /// Register `writer`, replacing any earlier one. It is called once per entity with the entity's
    /// id and the context passed to [`DigestHook::digest`], and must feed the same fields in the same
    /// order on every peer.
    pub fn register(&mut self, writer: impl Fn(u64, &C, &mut DigestWriter) + 'static) {
        self.writer = Some(Box::new(writer));
    }

    /// Remove the writer; later digests return `Ok(None)`.
    pub fn unregister(&mut self) {
        self.writer = None;
    }

    /// Whether a writer is registered.
    pub const fn is_registered(&self) -> bool {
        self.writer.is_some()
    }

    /// The digest of every entity in `ids` (strictly ascending) over `ctx`, or `Ok(None)` with no
    /// writer registered (the iterator is not touched).
    pub fn digest(&self, ctx: &C, ids: impl IntoIterator<Item = u64>) -> Result<Option<u64>, DigestError> {
        let Some(writer) = &self.writer else {
            return Ok(None);
        };
        let _span = tracing::trace_span!("world_digest").entered();
        let mut w = DigestWriter::new(self.settings.offset_basis, self.settings.float_rule);
        let mut previous: Option<u64> = None;
        for id in ids {
            if let Some(previous) = previous
                && id <= previous
            {
                return Err(DigestError::UnorderedIds { previous, id });
            }
            previous = Some(id);
            match self.settings.ids {
                DigestIds::U64 => w.u64(id),
                DigestIds::U32 => w.u32(u32::try_from(id).map_err(|_| DigestError::IdTooWide { id })?),
                DigestIds::Omit => {}
            }
            writer(id, ctx, &mut w);
        }
        Ok(Some(w.finish()))
    }
}

impl DigestHook<World> {
    /// [`DigestHook::digest`] over every body of `world` in index order; the writer's id is the body
    /// index ([`World::body_at`] turns it back into a [`crate::BodyId`]).
    pub fn digest_world(&self, world: &World) -> Result<Option<u64>, DigestError> {
        self.digest(world, (0..world.body_count()).map(|i| i as u64))
    }
}

#[cfg(test)]
mod tests;
