// SPDX-License-Identifier: MPL-2.0
//! A cheap hasher for the maps keyed by voice ids and entities, which the per-frame emitter
//! sync and the voice starts look up many times per emitter. The keys are engine-issued
//! integers, never untrusted input, so the flood resistance of the standard SipHash buys
//! nothing here while it costs most of each lookup.
//!
//! The mix is one rotate, xor and multiply by an odd constant per written word (the
//! multiplicative scheme of Knuth, TAOCP vol. 3 § 6.4). Sequential ids keep distinct low bits
//! (the bucket index) and the multiply spreads them into the high bits (the tag byte).

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// The 64-bit odd multiplier: 2^64 divided by the golden ratio, rounded to odd.
const MIX: u64 = 0x9E37_79B9_7F4A_7C15;

/// Hasher for integer-like keys (see the module docs).
#[derive(Clone, Copy, Default)]
pub(crate) struct IdHasher(u64);

impl IdHasher {
    #[inline]
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(MIX);
    }
}

impl Hasher for IdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for &word in words {
            self.mix(u64::from_le_bytes(word));
        }
        for &byte in rest {
            self.mix(u64::from(byte));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.mix(u64::from(n));
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.mix(u64::from(n));
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.mix(n);
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.mix(n as u64);
    }
}

/// A map keyed by voice ids or entities.
pub(crate) type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;
/// A set of voice ids or entities.
pub(crate) type IdSet<K> = HashSet<K, BuildHasherDefault<IdHasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{BuildHasher, Hash};

    fn hash_of<T: Hash>(value: T) -> u64 {
        BuildHasherDefault::<IdHasher>::default().hash_one(value)
    }

    #[test]
    fn sequential_ids_spread_over_buckets_and_tags() {
        // 1024 sequential ids: every low-10-bit bucket index distinct, and the top byte (the
        // probe tag) takes many values rather than one.
        let hashes: Vec<u64> = (1..=1024u64).map(hash_of).collect();
        let buckets: HashSet<u64> = hashes.iter().map(|h| h & 1023).collect();
        let tags: HashSet<u64> = hashes.iter().map(|h| h >> 57).collect();
        assert_eq!(buckets.len(), 1024);
        assert!(tags.len() > 100, "only {} distinct tags", tags.len());
    }

    #[test]
    fn same_key_same_hash_and_maps_work() {
        assert_eq!(hash_of(42u64), hash_of(42u64));
        assert_ne!(hash_of(42u64), hash_of(43u64));
        let mut map: IdMap<u64, u32> = IdMap::default();
        for id in 0..10_000u64 {
            map.insert(id << 32 | 7, id as u32);
        }
        assert_eq!(map.len(), 10_000);
        assert_eq!(map.get(&(1234 << 32 | 7)), Some(&1234));
    }
}
