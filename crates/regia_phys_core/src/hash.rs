// SPDX-License-Identifier: MPL-2.0
//! State hashing: the streaming word mix with the canonical float rule, and [`StateHash`].
//!
//! [`Mix`] is the desync hash's mixer (ADR-8047, ADR-8078): a seeded word mix where every `f32` and
//! `f64` goes through the canonical float rule (`-0.0` folds to `+0.0`, every NaN to one pattern), so
//! two peers whose states differ only in a zero sign or a NaN payload hash alike. `regia_detsim::hash`
//! builds its per-system ring on it, and the physics state hash uses the same words.
//!
//! [`StateHash`] is the per-type hook: a type folds its fields into a [`Mix`] in a fixed order.
//! Everything a Strict step keeps between ticks implements it and [`crate::Snapshot`].
//!
//! ```
//! use regia_phys_core::hash::{Mix, StateHash};
//!
//! struct Body {
//!     id: u32,
//!     pos: [f32; 3],
//! }
//!
//! impl StateHash for Body {
//!     fn hash_into(&self, mix: &mut Mix) {
//!         self.id.hash_into(mix);
//!         self.pos.hash_into(mix);
//!     }
//! }
//!
//! let a = Body { id: 7, pos: [0.0, 1.0, 2.0] };
//! let b = Body { id: 7, pos: [-0.0, 1.0, 2.0] };
//! assert_eq!(a.state_hash(), b.state_hash());
//! ```

mod mix;

pub use mix::{
    CANONICAL_NAN_F32, CANONICAL_NAN_F64, FloatRule, Mix, NeverFails, canonical_f32_bits, canonical_f64_bits,
};

/// The seed word of [`StateHash::state_hash`]: the bytes `RGPHYS01` read little-endian. A change to
/// the shared primitive folding or mixer convention bumps the digits. Versioned `DetState`
/// field schemas use their own `(STATE_TAG, STATE_VERSION)` namespace (ADR-14405).
pub const STATE_HASH_TAG: u64 = u64::from_le_bytes(*b"RGPHYS01");

/// A value that folds its state into a [`Mix`] in a fixed, platform-independent order.
///
/// Floats fold through [`Mix::f32`]/[`Mix::f64`] (the canonical float rule under the default
/// [`FloatRule::Canonical`]); integers fold as `u64` words; a slice folds its length first so `[a]`
/// then `[b, c]` differs from `[a, b]` then `[c]`. Implementations must fold fields in declaration
/// order and never iterate a hash container.
pub trait StateHash {
    /// Fold this value into `mix`.
    fn hash_into(&self, mix: &mut Mix);

    /// The value's hash on its own: a fresh [`Mix`] seeded with [`STATE_HASH_TAG`], this value folded,
    /// finished.
    fn state_hash(&self) -> u64 {
        let mut mix = Mix::new(STATE_HASH_TAG);
        self.hash_into(&mut mix);
        mix.finish()
    }
}

impl StateHash for f32 {
    #[inline]
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(*self);
    }
}

impl StateHash for f64 {
    #[inline]
    fn hash_into(&self, mix: &mut Mix) {
        mix.f64(*self);
    }
}

impl StateHash for bool {
    #[inline]
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(*self));
    }
}

/// Unsigned integers fold as their value widened to `u64`.
macro_rules! unsigned_state_hash {
    ($($t:ty),+) => {$(
        impl StateHash for $t {
            #[inline]
            fn hash_into(&self, mix: &mut Mix) {
                mix.u64(u64::from(*self));
            }
        }
    )+};
}
unsigned_state_hash!(u8, u16, u32, u64);

/// Signed integers fold as their two's-complement bits sign-extended to 64 bits.
macro_rules! signed_state_hash {
    ($($t:ty),+) => {$(
        impl StateHash for $t {
            #[inline]
            fn hash_into(&self, mix: &mut Mix) {
                mix.u64(i64::from(*self) as u64);
            }
        }
    )+};
}
signed_state_hash!(i8, i16, i32, i64);

impl<T: StateHash, const N: usize> StateHash for [T; N] {
    fn hash_into(&self, mix: &mut Mix) {
        // Fixed length: the type carries it, so no length word.
        for v in self {
            v.hash_into(mix);
        }
    }
}

impl<T: StateHash> StateHash for [T] {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.len() as u64);
        for v in self {
            v.hash_into(mix);
        }
    }
}

impl<T: StateHash> StateHash for Vec<T> {
    fn hash_into(&self, mix: &mut Mix) {
        self.as_slice().hash_into(mix);
    }
}

impl<T: StateHash> StateHash for Option<T> {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            None => mix.u64(0),
            Some(v) => {
                mix.u64(1);
                v.hash_into(mix);
            }
        }
    }
}

impl<A: StateHash, B: StateHash> StateHash for (A, B) {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
        self.1.hash_into(mix);
    }
}

impl<A: StateHash, B: StateHash, C: StateHash> StateHash for (A, B, C) {
    fn hash_into(&self, mix: &mut Mix) {
        self.0.hash_into(mix);
        self.1.hash_into(mix);
        self.2.hash_into(mix);
    }
}

impl<T: StateHash + ?Sized> StateHash for &T {
    #[inline]
    fn hash_into(&self, mix: &mut Mix) {
        (**self).hash_into(mix);
    }
}

#[cfg(test)]
mod tests {
    use super::{Mix, STATE_HASH_TAG, StateHash};

    #[test]
    fn floats_fold_through_the_canonical_rule() {
        assert_eq!(0.0f32.state_hash(), (-0.0f32).state_hash());
        assert_eq!(
            f32::from_bits(0x7fc0_0001).state_hash(),
            f32::from_bits(0xffc0_0000).state_hash()
        );
        assert_ne!(
            1.0f32.state_hash(),
            f32::from_bits(1.0f32.to_bits() + 1).state_hash()
        );
        assert_eq!(0.0f64.state_hash(), (-0.0f64).state_hash());
    }

    #[test]
    fn primitives_fold_the_same_words_as_mix() {
        let mut m = Mix::new(STATE_HASH_TAG);
        m.u64(7);
        m.f32(1.5);
        m.u64(u64::MAX);
        assert_eq!((7u32, 1.5f32, -1i32).state_hash(), m.finish());
    }

    #[test]
    fn slices_carry_their_length_arrays_do_not() {
        let a = (vec![1u32], vec![2u32, 3]);
        let b = (vec![1u32, 2], vec![3u32]);
        assert_ne!(a.state_hash(), b.state_hash());
        let mut m = Mix::new(STATE_HASH_TAG);
        m.u64(1);
        m.u64(2);
        assert_eq!([1u8, 2].state_hash(), m.finish());
        assert_ne!(None::<u32>.state_hash(), Some(0u32).state_hash());
    }

    /// The words are locked: this value is what the mix gives on every target. It moves only with a
    /// change to the mix or to the fold order above, and either change bumps [`STATE_HASH_TAG`].
    #[test]
    fn state_hash_is_locked() {
        let v = (
            [1.0f32, -0.0, f32::from_bits(0xffc0_1234)],
            vec![-3i32, 4],
            (Some(true), 0.1f64),
        );
        assert_eq!(v.state_hash(), LOCKED_TUPLE_HASH, "got {:#018x}", v.state_hash());
    }

    /// See [`state_hash_is_locked`].
    const LOCKED_TUPLE_HASH: u64 = 0xc290_e440_1540_a4a7;
}
